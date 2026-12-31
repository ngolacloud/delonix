//! `delonix pod` — real multi-container pods. N containers share the pod's
//! **network namespace** (same IP, `localhost` between them) as ONE unit, the
//! defining property of a Kubernetes Pod.
//!
//! The shared netns is a NAMED SDN netns on the holder (`pod-<name>`, with an IP
//! on `delonix0`); each container joins it via `--pod` (the re-exec
//! `nsenter … ip netns exec`, `cmd::container::reexec_into_netns`). The pod is
//! also what the CRI's root path referred to (`delonix pod create/rm`).
//!
//! **Membership without a registry** (like `cluster`/`stack`): each container
//! carries the label `delonix.io/pod=<name>`; the pod state is derived from
//! `Store::list`. Zero new store.
//!
//! **Shared IPC + UTS**: the FIRST container holds those namespaces; the peers
//! `setns` into them (`RunOpts.pod_infra_pid` → `RunSpec.pod_infra_pid`), so the
//! pod shares System V/POSIX IPC and the hostname — safe rootless because the
//! `--pod` re-exec already put us in the holder's userns (which owns them).
//! Shared **PID** (`shareProcessNamespace`) lands next.

use super::kinds as k;
use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::Subcommand;
use delonix_compute::Container;
use delonix_model::records::Status;
use delonix_model::{Error, Result};
use delonix_sdn::infra;

use super::container::{self, PodSpec};
use super::manifest::{self, ManifestDoc};
use super::output;
use super::util::open_stores;

/// Label that ties a container to its pod (membership, derived state).
pub(crate) use delonix_compute::pod::POD_LABEL;

/// The network the manifest DECLARED for the pod (`spec.network`), on every
/// member. A member's own record says `--net host` (it joins the pod's netns), so
/// reading the network back from it could never equal a declared custom network:
/// every second apply of a pod on `network: appnet` planned a replace.
pub(crate) const POD_NETWORK_LABEL: &str = "delonix.io/pod-network";

/// The address the pod's shared netns actually got, recorded on each member at create time.
///
/// `ls`/`describe`/`rm` used to RECOMPUTE it with `infra::container_ip`, which hardcodes the
/// default prefix (`10.200/16`). That was accidentally right only while every pod landed on
/// the default bridge — the moment `spec.network` started being honored, all three reported
/// (and `rm` *detached*) an address the pod never had. Same "membership from labels" idiom
/// as [`POD_LABEL`]: derived state, no new store.
pub(crate) use delonix_sdn::netops::POD_IP_LABEL;

// The member's position in `spec.containers`, recorded at create time.
//
// «The pod's first member» was a promise with nothing behind it. Membership is derived
// from [`POD_LABEL`] over `Store::list`, and that list is sorted by
// `Reverse(created_unix)` — in SECONDS. Two members of the same pod are created inside
// the same second, so they TIE, `sort_by_key` is stable, and the tie-break fell through
// to the order `read_dir` happened to return: filesystem order. Not the declared order,
// and not even stable between two roots.
//
// Measured 2026-09-09 on a two-member pod (`a`, `b`), ACH-011: on a pristine root the
// default landed on `a`; on the root of the full e2e battery it landed on `b` — same
// binary, same manifest. `pod exec`/`logs`/`cp`/`attach` all resolve through
// [`resolve_target`], so all four inherited it, and `describe`/`ls`/`actual` read the
// namespace, the owner and the last-applied off whichever member came out first.
//
// The manifest's order is the only thing a user can point at, and the container record
// did not carry it — only the `<pod>-<member>` name. So it is recorded here, same idiom
// as [`POD_IP_LABEL`]: a label on each member, derived state, no new store.
pub(crate) use delonix_compute::pod::POD_INDEX_LABEL;

/// Sort key for a pod's members: the declared order, then the name.
///
/// The name is not a cosmetic tie-break — it is what answers for pods created BEFORE the
/// index label existed. Those carry no index, so they all collapse onto the same first
/// component and the name decides. Alphabetical is not the order they were declared in,
/// which cannot be recovered, but it is the same on every root and on every run — and a
/// wrong-but-stable default is a thing a user can work around, while a coin flip is not.
pub(crate) fn member_order(c: &Container) -> (u32, String) {
    (
        c.labels
            .get(POD_INDEX_LABEL)
            .and_then(|v| v.parse().ok())
            .unwrap_or(u32::MAX),
        c.name.clone(),
    )
}

/// Every pod on the host with its members in declared order, keyed by pod name.
///
/// Shared by [`ls`] and [`actual`], which grouped `Store::list` by [`POD_LABEL`] with the
/// same eight lines each and then both read per-pod fields off `members.first()` — the
/// `read_dir` coin flip of [`POD_INDEX_LABEL`], twice.
fn pods_by_label(store: &delonix_state::Store) -> Result<BTreeMap<String, Vec<Container>>> {
    let mut pods: BTreeMap<String, Vec<Container>> = BTreeMap::new();
    for c in store.list()? {
        if let Some(pod) = c.labels.get(POD_LABEL) {
            pods.entry(pod.clone()).or_default().push(c);
        }
    }
    for members in pods.values_mut() {
        members.sort_by_key(member_order);
    }
    Ok(pods)
}

/// The pod's real address: what was allocated at attach time, read back from any member's
/// label. Falls back to the legacy recomputation for pods created before the label existed
/// (those are all on the default bridge, where the recomputation is correct).
fn pod_ip(members: &[Container], netns: &str) -> String {
    members
        .iter()
        .find_map(|c| c.labels.get(POD_IP_LABEL).cloned())
        .unwrap_or_else(|| infra::container_ip(netns))
}

#[derive(Subcommand)]
pub enum PodCmd {
    /// Create a pod (N containers sharing a netns) from a manifest (`kind: Pod`).
    Create {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
    /// Stop every member of a pod (SIGTERM, then SIGKILL) — Podman `pod stop`.
    Stop {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
        /// Seconds to wait before SIGKILL (default 10).
        #[arg(short = 't', long = "time", default_value_t = 10)]
        time: u64,
    },
    /// Start every member of a pod — Podman `pod start`.
    Start {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
    },
    /// Start a pod and wait until it serves, idempotently.
    ///
    /// The verb a systemd socket unit calls on the first packet, so an idle pod can
    /// be STOPPED and its memory given back while its ports stay up (ADR-0150). It
    /// answers 0 only once every member with a readinessProbe passes it.
    ///
    /// When the memory it held is taken, it first puts other idle workloads that
    /// opted in to sleep, then waits up to `--timeout`, then fails and says how much
    /// is missing. A workload that is working is never stopped for another one.
    ///
    /// `--install-units` puts one socket in front of EVERY tcp port the pod
    /// publishes and moves the pod to private ones. That is the opt-in: `system
    /// finops --reclaim --apply` stops the whole pod once every member is idle, and
    /// a packet on any of the ports starts all of them. What a member kept in memory
    /// is lost, as in any stop. Only those ports wake it: traffic that reaches the
    /// pod by its address, a Service or an Ingress does not.
    Activate {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
        /// Seconds to find memory for it and wait for its probes, before giving up LOUDLY.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Write one socket + proxy pair per published port that call this verb on the first packet, and enable them.
        #[arg(long = "install-units")]
        install_units: bool,
        /// Remove the units written by `--install-units` and publish the pod's own ports again.
        #[arg(long = "uninstall-units", conflicts_with = "install_units")]
        uninstall_units: bool,
        /// Seconds the proxy stays after the last connection closes, before the socket re-arms alone.
        #[arg(long = "exit-idle", default_value_t = 300)]
        exit_idle: u64,
    },
    /// Stop then start every member of a pod — Podman `pod restart`.
    Restart {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
        /// Seconds to wait before SIGKILL on the stop half (default 10).
        #[arg(short = 't', long = "time", default_value_t = 10)]
        time: u64,
    },
    /// Remove one or more pods and all their members — Podman `pod rm` (same as `delete pod`).
    Rm {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: Vec<String>,
        /// Remove even if members are running (stops them first).
        #[arg(short, long)]
        force: bool,
    },
    /// Logs of a pod's container (defaults to the first member).
    Logs {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
        /// Which container (its short name inside the pod). Default: the first.
        #[arg(short = 'c', long)]
        container: Option<String>,
        #[arg(long, short)]
        follow: bool,
        /// Show only the last N lines.
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
        /// Show only lines at or after this point, as in `container logs --since`.
        #[arg(long, value_name = "WHEN")]
        since: Option<String>,
        /// Prefix each line with its RFC3339 timestamp, as in `container logs -t`.
        #[arg(short = 't', long)]
        timestamps: bool,
    },
    /// Execute a command inside one member of a pod (defaults to the first).
    Exec {
        /// Interactive (attaches stdin).
        #[arg(short = 'i', long)]
        interactive: bool,
        /// Allocate a pseudo-terminal.
        #[arg(short = 't', long)]
        tty: bool,
        /// Extra environment variable (`KEY=VAL`) for this call only, on top of
        /// the container's own env. Repeatable.
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// Working directory for this call only (default: the container's own
        /// configured `workdir`, or `/`).
        #[arg(short = 'w', long = "workdir")]
        workdir: Option<String>,
        /// Run as this user for this call only: `uid[:gid]` or `name[:group]`
        /// (resolved against the container's own `/etc/passwd`/`/etc/group`).
        /// Default: the container's own configured user.
        #[arg(short = 'u', long = "user")]
        user: Option<String>,
        /// Which container (its short name inside the pod). Default: the first.
        #[arg(short = 'c', long)]
        container: Option<String>,
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Copy files between the host and one member of a pod.
    ///
    /// Exactly one side is `pod:/path` (e.g. `delonix pod cp web:/etc/hosts .`),
    /// same convention as `container cp`. Use `--container` when the pod has
    /// more than one member and the first isn't the one you mean.
    Cp {
        /// Which container (its short name inside the pod). Default: the first.
        #[arg(short = 'c', long)]
        container: Option<String>,
        src: String,
        dst: String,
    },
    /// Re-attach to a pod member's output stream (output only).
    ///
    /// Same contract as `container attach`: this engine keeps no live stdin
    /// conduit to an already-started detached container, so `-i`/`--interactive`
    /// is refused with a clear error instead of silently doing nothing.
    Attach {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
        /// Which container (its short name inside the pod). Default: the first.
        #[arg(short = 'c', long)]
        container: Option<String>,
        /// Refused: stdin forwarding isn't supported (see the command's own doc above).
        #[arg(short, long)]
        interactive: bool,
    },
    /// Forward one or more host ports to ports inside the pod's netns.
    ///
    /// Each `hostPort[:podPort]` binds `127.0.0.1:hostPort` on this host (loopback
    /// only, same default-safe posture as the rest of this engine's port
    /// publishing) and relays every accepted connection into the pod's shared
    /// network namespace, where `podPort` (defaulting to the same number as
    /// `hostPort`) is reached over the pod's own loopback — the same semantics a
    /// real Kubernetes Pod gives `kubectl port-forward`.
    ///
    /// Runs in the FOREGROUND, blocking until Ctrl-C, like `kubectl
    /// port-forward` — it is not a background service.
    PortForward {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
        /// `hostPort[:podPort]`, repeatable.
        #[arg(required = true)]
        ports: Vec<String>,
    },
    /// List pods and their members — Docker/Podman `pod ps` (same as `get pods`).
    #[command(visible_alias = "ls")]
    Ps {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
        /// Show only pods in this isolation namespace.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
    },
    /// Exit 0 if the pod exists, 1 if not (prints nothing) — Podman `pod exists`.
    Exists {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: String,
    },
    /// Remove every stopped pod (no running member) — Podman `pod prune`.
    Prune {
        /// Remove without asking for confirmation.
        #[arg(short, long)]
        force: bool,
    },
    /// Send a signal to every member of a pod — Podman `pod kill`.
    Kill {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: Vec<String>,
        /// Signal name (`KILL`, `SIGKILL`, case-insensitive, `SIG` prefix
        /// optional) or number (`9`).
        #[arg(short = 's', long, default_value = "KILL")]
        signal: String,
    },
    /// Suspend every member of a pod (freeze its cgroup) — Podman `pod pause`.
    Pause {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: Vec<String>,
    },
    /// Resume every member of a pod suspended with `pause` — Podman `pod unpause`.
    Unpause {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: Vec<String>,
    },
    /// Live resource usage of every member of a pod — Podman `pod stats`.
    Stats {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: Vec<String>,
    },
    /// Processes running in every member of a pod — Podman `pod top`.
    Top {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: Vec<String>,
    },
    /// JSON detail of a pod and its members — Docker/Podman `pod inspect`.
    Inspect {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::pods))]
        pod: Vec<String>,
    },
}

pub fn run(action: PodCmd) -> Result<()> {
    match action {
        PodCmd::Create { file } => {
            let path = manifest::resolve_path(file)?;
            let docs = manifest::load(&path)?;
            apply(&docs)
        }
        PodCmd::Stop { pod, time } => pod_stop(&pod, time),
        PodCmd::Start { pod } => pod_start(&pod),
        PodCmd::Activate {
            pod,
            timeout,
            install_units,
            uninstall_units,
            exit_idle,
        } => {
            if install_units {
                super::hibernate::arm_pod(&pod, timeout, exit_idle)
            } else if uninstall_units {
                super::hibernate::disarm_pod(&pod)
            } else {
                super::hibernate::activate_pod(&pod, timeout)
            }
        }
        PodCmd::Restart { pod, time } => pod_restart(&pod, time),
        PodCmd::Rm { pod, force } => match pod.as_slice() {
            [one] => remove_pod(one, force),
            many => container::for_each_id(many, |p| remove_pod(p, force)),
        },
        PodCmd::Logs {
            pod,
            container,
            follow,
            tail,
            since,
            timestamps,
        } => {
            let (images, store) = open_stores()?;
            let target = resolve_target(&store, &pod, container.as_deref())?;
            container::cmd_logs(
                &images,
                &store,
                &target.name,
                follow,
                tail,
                since.as_deref(),
                timestamps,
            )
        }
        PodCmd::Exec {
            interactive,
            tty,
            env,
            workdir,
            user,
            container,
            pod,
            command,
        } => exec(
            &pod,
            container.as_deref(),
            interactive,
            tty,
            &env,
            workdir.as_deref(),
            user.as_deref(),
            &command,
        ),
        PodCmd::Cp {
            container,
            src,
            dst,
        } => cp(container.as_deref(), &src, &dst),
        PodCmd::Attach {
            pod,
            container,
            interactive,
        } => attach(&pod, container.as_deref(), interactive),
        PodCmd::PortForward { pod, ports } => port_forward(&pod, &ports),
        PodCmd::Ps { output, namespace } => ls(output, namespace.as_deref()),
        PodCmd::Exists { pod } => pod_exists(&pod),
        PodCmd::Prune { force } => pod_prune(force),
        PodCmd::Kill { pod, signal } => pod_kill(&pod, &signal),
        PodCmd::Pause { pod } => pod_pause(&pod, true),
        PodCmd::Unpause { pod } => pod_pause(&pod, false),
        PodCmd::Stats { pod } => pod_stats(&pod),
        PodCmd::Top { pod } => pod_top(&pod),
        PodCmd::Inspect { pod } => pod_inspect(&pod),
    }
}

/// Applies the `kind: Pod` documents of a manifest.
pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    apply_only(docs, None)
}

/// [`apply`] restricted to the Pods named in `only` — a rolling replace's batch
/// (ADR-0123 D2). The WHOLE manifest still decides which pods a policy governs,
/// so an instance replaced on its own is created closed exactly when the full
/// apply would have created it closed.
pub(crate) fn apply_only(docs: &[ManifestDoc], only: Option<&[String]>) -> Result<()> {
    // The pods some policy document governs are created CLOSED (ADR-0069 D6).
    let governed = super::firewall::policy_targets(docs);
    let pods: Vec<&ManifestDoc> = manifest::of_kind(docs, k::POD)
        .into_iter()
        .filter(|d| only.is_none_or(|o| o.contains(&d.metadata.name)))
        .collect();
    // ADR-0127: a Pod that `dependsOn` others is created after them, once each
    // meets its condition. The validate refused unknown names and cycles, so
    // the order exists; each dependency is waited for once per apply.
    let mut waited: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for doc in dependency_order(&pods) {
        let spec: PodSpec = manifest::spec_of(doc)?;
        for dep in &spec.depends_on {
            let key = format!("{}:{:?}", dep.pod, dep.condition);
            if !waited.insert(key) {
                continue;
            }
            super::stack::wait_pod_condition(docs, &dep.pod, dep.condition).map_err(|pending| {
                Error::Runtime {
                    context: "pod",
                    message: super::po::tf(
                        "Pod '{name}' waits for Pod/{pending} to be {cond}, and it was not after {secs} s — '{name}' was not created",
                        &[
                            ("name", super::stack::written_pod_name(doc)),
                            ("pending", &pending),
                            ("cond", &format!("{:?}", dep.condition)),
                            ("secs", &super::stack::ROLLOUT_DEADLINE.as_secs().to_string()),
                        ],
                    ),
                }
            })?;
        }
        let hold = governed.contains(doc.metadata.name.as_str());
        let mut spec = spec;
        if doc
            .metadata
            .annotations
            .contains_key(super::compose::LOWERED_SERVICE)
        {
            // After the author's own `hostAliases` (the lowered `extra_hosts:`):
            // in `/etc/hosts` the first line naming a host wins.
            spec.host_aliases
                .extend(lowered_service_aliases(docs, doc, &spec.network)?);
        }
        create_pod(
            &doc.metadata.name,
            doc.metadata.namespace.clone(),
            spec,
            hold,
            &doc.metadata.labels,
        )?;
    }
    Ok(())
}

/// The Pod documents in an order where each comes after every Pod its
/// `dependsOn` names (by written name, so all of a Pod's instances come before
/// a dependant), keeping the manifest's order otherwise. A cycle cannot reach
/// here — the validate refuses it — and would only leave the rest in manifest
/// order.
fn dependency_order<'a>(pods: &[&'a ManifestDoc]) -> Vec<&'a ManifestDoc> {
    let deps_of = |d: &ManifestDoc| -> Vec<String> {
        d.spec
            .get("dependsOn")
            .and_then(|v| v.as_sequence())
            .into_iter()
            .flatten()
            .filter_map(|e| e.get("pod").and_then(|p| p.as_str()).map(str::to_string))
            .collect()
    };
    let mut out: Vec<&ManifestDoc> = Vec::with_capacity(pods.len());
    let mut left: Vec<&ManifestDoc> = pods.to_vec();
    while !left.is_empty() {
        let pending_names: std::collections::BTreeSet<&str> = left
            .iter()
            .map(|d| super::stack::written_pod_name(d))
            .collect();
        let pos = left.iter().position(|d| {
            let me = super::stack::written_pod_name(d);
            deps_of(d)
                .iter()
                .all(|p| p == me || !pending_names.contains(p.as_str()))
        });
        match pos {
            Some(i) => out.push(left.remove(i)),
            None => {
                out.append(&mut left);
            }
        }
    }
    out
}

/// Dry-run: the Pod spec with every `#[serde(default)]` materialized.
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: PodSpec = manifest::spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

/// The name of the pod's shared SDN netns (created once on the holder).
pub(crate) fn pod_netns_name(name: &str) -> String {
    format!("pod-{name}")
}

/// The existing pod whose netns the holder could confuse with `name`'s, if any.
///
/// The holder used to name a pod's netns by the first 12 characters of
/// `pod-<name>` (`infra::sanitize`): `frontend-a` and `frontend-b` both became
/// `pod-frontend`, and creating the second destroyed the first's network
/// (2026-12-02 production review, H7). `infra::netns_name` now gives a long pod
/// name `pod-` + a hash, so two LONG names that share a prefix no longer meet.
///
/// What can still meet is the TRUNCATED name, `infra::netns_name`'s fallback
/// for a pod that is running from before the change, and the name of a SHORT
/// pod (8 characters or fewer), which is `pod-<name>` under either rule. While
/// a long pod's new netns is absent (before its attach, after a holder
/// respawn) the fallback would hand it that other pod's network. So a pod is
/// refused when its truncated name equals another pod's and either of them is
/// short, or the other still lives under its truncated name. `resolved` is the
/// name `infra::netns_name` gives an existing pod.
fn netns_collision<'a>(
    name: &str,
    existing: impl IntoIterator<Item = &'a String>,
    resolved: &dyn Fn(&str) -> String,
) -> Option<&'a str> {
    let truncated = |n: &str| infra::sanitize(&pod_netns_name(n));
    let is_short = |n: &str| pod_netns_name(n).len() <= 12;
    let mine = truncated(name);
    existing
        .into_iter()
        .find(|other| {
            other.as_str() != name
                && truncated(other) == mine
                && (is_short(name) || is_short(other) || resolved(&pod_netns_name(other)) == mine)
        })
        .map(String::as_str)
}

/// A pod name that is safe as a netns/container name prefix. The downstream
/// `attach_container`/container-name paths sanitize too, but a clear error here
/// beats a surprising failure later.
fn valid_pod_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "invalid pod name '{name}' — use letters, digits, '.' or '-' (no leading '-')"
        )))
    }
}

/// The SDN network a pod's shared netns attaches to, from `spec.network`.
///
/// `create_pod` used to pass a hardcoded `ingress` here, so `spec.network` was parsed,
/// documented as a delonix extension, and had no effect whatsoever — a pod declared on a
/// custom network came up on the default bridge, unreachable from the network it asked for
/// and reachable by everything on the one it got. Measured in
/// `docs/discovery/46_GAPS_ENCONTRADOS.md` §4.4.
///
/// `host`/`none`/empty keep meaning the default bridge: a pod IS a shared netns, so it
/// never gets the host's, and `host` is the field's default — erroring on it would reject
/// every pod manifest that exists.
fn pod_network(spec_network: &str) -> &str {
    match spec_network.trim() {
        "" | "host" | "none" => "ingress",
        other => other,
    }
}

/// A pod name is unique on the node; the same name in another namespace is a
/// conflict, never «already exists».
fn check_pod_namespace(name: &str, want: &str, have: &str) -> Result<()> {
    let have = if have.is_empty() { "default" } else { have };
    if want.eq_ignore_ascii_case(have) {
        return Ok(());
    }
    Err(Error::Conflict(format!(
        "pod '{name}' already exists in namespace '{have}'; a pod name is unique on the node, so '{want}' cannot reuse it"
    )))
}

/// The labels every member of a pod carries: the engine's address and network
/// (see [`POD_IP_LABEL`]), then the document's own.
///
/// One function and not three pushes at the call site because the ORDER and the
/// filter are the contract: the engine's labels go on first, the document's
/// cannot be reserved, so a manifest can never shadow the ones that identify
/// the pod. It is also the only part of `create_pod` that can be tested without
/// an engine, and the part that was missing.
fn stamp_member_labels(
    pod: &str,
    members: &mut [delonix_compute::RunOpts],
    ip: &str,
    network: &str,
    user_labels: &BTreeMap<String, String>,
) {
    let declared = user_label_pairs(pod, user_labels);
    for opts in members.iter_mut() {
        opts.labels.push(format!("{POD_IP_LABEL}={ip}"));
        opts.labels.push(format!("{POD_NETWORK_LABEL}={network}"));
        opts.labels.extend(declared.iter().cloned());
    }
}

/// ADR-0127 F2: the other services of the compose project a lowered Pod came
/// from, by SERVICE name — `db`, not the pod name `shop-db` — at the address
/// each one's pod already has.
///
/// What `compose up` writes into a service's `/etc/hosts`
/// (`compose::service_host_entries`), and for the same reason: the engine's DNS
/// answers names node-wide, so a `networkAlias: db` would let two stacks that
/// both have a `db` resolve each other's. A Pod's `hostAliases` are per pod.
/// Only peers on the same network are listed, and only the ones that exist when
/// this pod is created — its `dependsOn` are, which is what every template's
/// `depends_on` names. The peers are this apply's own documents, so another
/// stack's pods never appear.
fn lowered_service_aliases(
    docs: &[ManifestDoc],
    doc: &ManifestDoc,
    network: &str,
) -> Result<Vec<delonix_compute::pod::HostAlias>> {
    use super::compose::{LOWERED_PROJECT, LOWERED_SERVICE};
    let annotation = |d: &ManifestDoc, key: &str| d.metadata.annotations.get(key).cloned();
    let project = annotation(doc, LOWERED_PROJECT);
    let (_, store) = open_stores()?;
    let mut peers: Vec<(String, String, Option<String>)> = Vec::new();
    for other in manifest::of_kind(docs, k::POD) {
        if other.metadata.name == doc.metadata.name || annotation(other, LOWERED_PROJECT) != project
        {
            continue;
        }
        let Some(service) = annotation(other, LOWERED_SERVICE) else {
            continue;
        };
        let net = other
            .spec
            .get("network")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let ip = members_of(&store, &other.metadata.name)?
            .iter()
            .find_map(|c| c.labels.get(POD_IP_LABEL).cloned());
        peers.push((service, net, ip));
    }
    let me = annotation(doc, LOWERED_SERVICE).unwrap_or_default();
    Ok(service_aliases(&me, network, &peers))
}

/// The pure part of [`lowered_service_aliases`]: one alias per peer SERVICE on
/// `network` that has an address, the first instance of a replicated one.
fn service_aliases(
    me: &str,
    network: &str,
    peers: &[(String, String, Option<String>)],
) -> Vec<delonix_compute::pod::HostAlias> {
    let mut out: Vec<delonix_compute::pod::HostAlias> = Vec::new();
    for (service, net, ip) in peers {
        let Some(ip) = ip else { continue };
        if service == me || net != network || out.iter().any(|a| a.hostnames[0] == *service) {
            continue;
        }
        // An address recorded with its prefix length is the host part only.
        let ip = ip.split('/').next().unwrap_or(ip).to_string();
        out.push(delonix_compute::pod::HostAlias {
            ip,
            hostnames: vec![service.clone()],
        });
    }
    out
}

/// `metadata.labels` of a Pod document, as the `k=v` list [`delonix_compute::RunOpts`]
/// takes.
///
/// A `Service` picks its backends from the labels on the CONTAINER records
/// (`service::match_count` filters `Store::list` by them), and nothing put a Pod
/// document's `metadata.labels` there. Measured on this branch before the fix, a
/// member of a pod declared with `labels: {app: web}` got exactly
///
/// ```text
/// ["delonix.io/pod=web", "delonix.io/pod-role=app.app", "delonix.io/pod-index=0"]
/// ```
///
/// while `stack validate` answered `OK` for a Service whose `selector.matchLabels`
/// was `{app: web}`: the validator compares the selector against the DOCUMENT's
/// labels (`cmd::stack`), so it promised a match the apply could not keep and the
/// VIP would answer an RST with nothing red anywhere. `kind: Container` was
/// repaired for this once already (`container::with_metadata_labels`); `Pod` was
/// not — and `Application` and `Job` lower to a Pod, so no Service could select
/// one of those either. The published `examples/compute/pod.yaml` writes these
/// labels in its own full-pod scenario, and its list of fields «accepted but
/// IGNORED» does not mention them.
///
/// Keys under [`reconcile::RESERVED_LABEL_PREFIX`] are the engine's own —
/// [`POD_LABEL`] is how members are FOUND — so they are dropped with a notice
/// rather than refused, which is what this engine already answers for a
/// reserved key elsewhere: `reconcile::user_labels_field` and
/// `reconcile::labels_delta` filter the same prefix out of a Network's and a
/// Volume's labels instead of failing their apply. `validate` names the key
/// first (`manifest::check_reserved_labels`), so the drop is not a surprise.
fn user_label_pairs(pod: &str, labels: &BTreeMap<String, String>) -> Vec<String> {
    let mut out = Vec::with_capacity(labels.len());
    for (key, value) in labels {
        if key.starts_with(super::reconcile::RESERVED_LABEL_PREFIX) {
            output::warn(&super::po::tf(
                "pod '{pod}': metadata.labels '{key}' is reserved for the engine, \
                 so it is NOT set on the members — '{prefix}' labels are how a pod \
                 finds them",
                &[
                    ("pod", pod),
                    ("key", key),
                    ("prefix", super::reconcile::RESERVED_LABEL_PREFIX),
                ],
            ));
            continue;
        }
        out.push(format!("{key}={value}"));
    }
    out
}

pub(crate) fn create_pod(
    name: &str,
    namespace: Option<String>,
    spec: PodSpec,
    hold: bool,
    // The document's own labels. Taken as an argument and not read off the spec
    // because a Pod spec has no `labels` field: they live in `metadata`, the k8s
    // shape, and this is the one place that can put them on a member.
    user_labels: &BTreeMap<String, String>,
) -> Result<()> {
    let ns = namespace.clone().unwrap_or_else(|| "default".to_string());
    let created = start_pod(name, namespace, spec, hold, user_labels);
    if created.is_err() {
        let (_, store) = open_stores()?;
        if members_of(&store, name)?.is_empty() {
            remove_shared_empty_dirs(name, &ns);
        }
    }
    created
}

/// On a volume: the pod whose `emptyDir` it backs.
const EMPTY_DIR_LABEL: &str = "delonix.io/pod-emptydir";

/// The store the pod's own volumes live in: its namespace's, where its members
/// look a volume name up first.
fn empty_dir_store(ns: &str) -> Result<delonix_volume::VolumeStore> {
    let root = super::util::state_root();
    Ok(match ns {
        "" | "default" => delonix_volume::VolumeStore::open(root)?,
        _ => delonix_volume::VolumeStore::open_scoped(root, ns)?,
    })
}

/// Creates, empty, the volumes behind the pod's shared `emptyDir`s.
fn create_shared_empty_dirs(pod: &str, ns: &str, names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    // One from an earlier pod of this name whose members went away one by one: an
    // `emptyDir` never outlives its pod.
    remove_shared_empty_dirs(pod, ns);
    let store = empty_dir_store(ns)?;
    for n in names {
        if store.inspect(n).is_ok() {
            return Err(Error::Conflict(format!(
                "pod '{pod}': the volume '{n}' its shared emptyDir would use already exists and \
                 is not the engine's — rename it"
            )));
        }
        let vol = store.create(n)?;
        std::fs::write(
            store
                .volume_dir(n)
                .join(delonix_linux::volume_seed::NO_SEED_FILE),
            "",
        )?;
        // Kubernetes' mode for an `emptyDir`: members may run as different users.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&vol.mountpoint, std::fs::Permissions::from_mode(0o777))?;
        let label = (EMPTY_DIR_LABEL.to_string(), Some(pod.to_string()));
        store.set_metadata(n, &[label], &[])?;
    }
    Ok(())
}

/// Removes the volumes of [`create_shared_empty_dirs`]. Best-effort and said: the
/// pod itself is gone, and what stays is a volume the operator can see.
fn remove_shared_empty_dirs(pod: &str, ns: &str) {
    let Ok(store) = empty_dir_store(ns) else {
        return;
    };
    for v in store.list().unwrap_or_default() {
        if v.labels.get(EMPTY_DIR_LABEL).map(String::as_str) != Some(pod) {
            continue;
        }
        if let Err(e) = store.remove_with(&v.name, Some(&delonix_linux::remove_tree_mapped)) {
            output::warn(&super::po::tf(
                "pod '{pod}': its emptyDir volume '{vol}' was not removed: {err}",
                &[("pod", pod), ("vol", &v.name), ("err", &e.to_string())],
            ));
        }
    }
}

/// [`create_pod`] without the cleanup of the volumes it makes.
fn start_pod(
    name: &str,
    namespace: Option<String>,
    mut spec: PodSpec,
    hold: bool,
    // The document's own labels. Taken as an argument and not read off the spec
    // because a Pod spec has no `labels` field: they live in `metadata`, the k8s
    // shape, and this is the one place that can put them on a member.
    user_labels: &BTreeMap<String, String>,
) -> Result<()> {
    valid_pod_name(name)?;
    let (images, store) = open_stores()?;

    // Idempotent ("ensure present"): if the pod already has containers, do nothing.
    let already = members_of(&store, name)?;
    // A pod name is unique on the node (the shared netns and the member names
    // `<pod>-<member>` are not namespaced). The same name asked for in ANOTHER
    // namespace is a different resource and must not be answered «already
    // exists, nothing to do» — that reported success for a pod that was never
    // created, and left the caller believing its workload was running.
    if let Some(first) = already.first() {
        check_pod_namespace(
            name,
            namespace.as_deref().unwrap_or("default"),
            &first.namespace,
        )?;
    }
    if !already.is_empty() {
        println!(
            "pod/{name}: already exists ({} container(s)), nothing to do",
            already.len()
        );
        return Ok(());
    }

    // `nodeSelector` (ADR-0123 D2): refused before anything exists, the way
    // the kubelet's admission refuses a pod whose selector this node fails.
    if !spec.node_selector.is_empty() {
        let labels = super::node::selection_labels()?;
        let miss = super::node::selector_mismatches(&spec.node_selector, &labels);
        if !miss.is_empty() {
            return Err(Error::Invalid(format!(
                "pod '{name}': spec.nodeSelector does not match this node — {}. Label the node \
                 with a `kind: Node`, or drop the selector",
                miss.join("; ")
            )));
        }
    }

    let pods = pods_by_label(&store)?;
    if let Some(other) = netns_collision(name, pods.keys(), &infra::netns_name) {
        return Err(Error::Conflict(format!(
            "pod '{name}' could share the pod network of pod '{other}': both answer to the \
             network namespace '{}' (a pod named with 8 characters or fewer, or one created \
             before pod network names became unique, uses its first 12 characters). Rename \
             this pod, or recreate '{other}' so it gets a unique network name",
            infra::sanitize(&pod_netns_name(name))
        )));
    }

    // 1. The pod's SHARED netns on the SDN (holder). One attach for the whole pod.
    let netns = pod_netns_name(name);
    let ns = namespace.clone().unwrap_or_else(|| "default".to_string());
    let net = pod_network(&spec.network);
    // Read BEFORE the attach, so `netBurst` with no `netBps` is refused while
    // nothing has been created yet, and before `spec` is moved into
    // `pod_member_run_opts` below.
    let pod_rate = delonix_compute::pod::PodNetns::read(name, &spec)?.rate;
    // And every translation that can refuse the spec, for the same reason: one
    // that failed after the attach left the pod's network behind (#1779).
    check_translation(name, namespace.clone(), &spec, &netns)?;
    // Announced because it is the one phase that belongs to the POD rather than
    // to any member, and it is silent: it may have to bring the whole holder up
    // (`ensure_up`), which is seconds. Until now the first thing a `pod create`
    // printed was a container id from somewhere inside member one.
    let (_, ip) = output::announced(super::po::t("pod network"), "🌐", || {
        infra::attach_container(&netns, net, &ns).map_err(|e| Error::Runtime {
            context: "pod",
            message: format!("failed to create the pod netns '{netns}': {e}"),
        })
    })?;
    // Every failure from here to the first member releases the network with it.
    let mut attached = Attached(Some((&netns, &ip)));
    container::refuse_if_namespace_isolation_inert(&ns)?;
    // `spec.netBps`: the pod's bandwidth cap, on the pod's OWN veth and applied
    // exactly once. It cannot travel on a member's `RunOpts` — a member's
    // network is `host`, and `preflight` refuses a rate there because such a
    // container has no veth to shape. The pod does: `pod_network` resolved
    // `host`/`none` to the default bridge above, so the attach always made one.
    //
    // The netns name goes where a container id goes, which is this function's
    // own convention already: `attach_container`, `detach_container` and
    // `apply_firewall_all` are all called with `&netns` on the lines around
    // this one, because `vh_name` is a pure hash of the netns name and the pod's
    // netns is the thing that owns the wire.
    //
    // Before the members exist, like the policy hold below: a pod that cannot be
    // capped is not started half-capped.
    if let Some((bps, burst)) = &pod_rate {
        let parsed = delonix_sdn::parse_net_rate(bps, burst.as_deref()).map_err(|e| {
            Error::Invalid(format!(
                "pod '{name}': invalid spec.netBps/spec.netBurst: {e}"
            ))
        });
        let r = parsed?;
        if let Err(e) = infra::set_net_rate(&netns, r.rate_bit, r.burst_bytes) {
            return Err(Error::Runtime {
                context: "pod",
                message: format!("pod '{name}': could not apply spec.netBps: {e}"),
            });
        }
    }
    apply_pod_namespace_isolation(&netns, &ip, &ns)?;
    // A governed pod's address is closed BEFORE any member exists to use it; if the
    // chain cannot be installed the pod is not started.
    if hold {
        let closed = container::policy_hold_firewall(&ns);
        if let Err(e) = delonix_sdn::infra::apply_firewall_all(&netns, &[ip.as_str()], &closed) {
            return Err(Error::Runtime {
                context: "pod",
                message: format!(
                    "pod '{name}' could not be created closed (policy hold), so it was not started: {e}"
                ),
            });
        }
    }

    // The `emptyDir`s its containers share, before the first of them starts.
    delonix_compute::pod::share_empty_dirs(name, &mut spec)
        .and_then(|names| create_shared_empty_dirs(name, &ns, &names))?;

    // 1b. `initContainers` (ADR-0123 D2): each runs to completion, in order, in
    // the pod's netns, before any member exists. One that fails stops the pod
    // here, and the netns goes with it: nothing half-started is left behind.
    let inits = std::mem::take(&mut spec.init_containers);
    let init_opts = container::pod_init_run_opts(name, namespace.clone(), inits, &spec, &netns)?;
    for opts in init_opts {
        let cname = opts.name.clone().unwrap_or_else(|| format!("{name}-init"));
        output::announced(&cname, "⏳", || {
            run_init(&images, &store, name, &cname, opts)
        })?;
    }

    // 2. Each container joins THAT netns (via `--pod`) — same IP, localhost peers.
    // The FIRST container holds the pod's IPC/UTS namespaces; the rest join them
    // (via `pod_infra_pid`), so the pod shares System V/POSIX IPC + the hostname.
    let declared_network = spec.network.clone();
    let mut members = container::pod_member_run_opts(name, namespace, spec, &netns)?;
    // Record the address the pod REALLY got, so nothing downstream has to guess it (see
    // [`POD_IP_LABEL`]). Set here and not in `pod_member_run_opts` because the attach —
    // the only thing that knows the address — happens after that function's inputs are
    // fixed but before it is called.
    stamp_member_labels(name, &mut members, &ip, &declared_network, user_labels);
    let count = members.len();
    let first = members.remove(0);
    let first_name = first.name.clone().unwrap_or_else(|| format!("{name}-c0"));
    // One announced line per MEMBER, by name. `cmd_run` already draws its own
    // delayed spinner over the silent phase (unpacking an image), but that line
    // says only «unpacking the image» — measured on a three-container pod it
    // appeared three times, identical and anonymous, with nothing tying any of
    // them to a member. Naming the member is what makes a slow pod readable:
    // the question is never «is something unpacking», it is «which one».
    if let Err(e) = output::announced(&first_name, "📦", || {
        container::cmd_run(&images, &store, first)
    }) {
        // `remove_pod` releases the network with the member's record. A member
        // that left no record is the guard's; one that would not go keeps both.
        if remove_pod(name, true).is_ok() || !members_of(&store, name)?.is_empty() {
            attached.keep();
        }
        return Err(e);
    }
    attached.keep();
    // The hold lives on the head member's record, like every other pod-level
    // fact (ownership, last-applied), and goes in as soon as it exists so a
    // restart of the pod cannot reopen it.
    if hold {
        if let Some((head_id, _)) = pod_view(&store, name)? {
            store.update(&head_id, |h| {
                h.firewall = Some(container::policy_hold_firewall(&h.namespace));
                h.annotations.insert(
                    container::POLICY_HOLD_ANNOTATION.to_string(),
                    "1".to_string(),
                );
                true
            })?;
        }
    }
    // The cgroup-delegation warning is about the ENVIRONMENT the members share,
    // and member one has just answered it — either it warned or there was
    // nothing to warn about. The engine dedups with a `Once`, but a `Once` sees
    // one PROCESS and every member is its own (the `--pod` re-exec), so without
    // this the same eight-line block came out once per member: measured, three
    // times on a three-container pod, interleaved with the progress lines.
    //
    // AFTER the first member and not before it, deliberately. The obvious
    // version — test up here and silence everyone — was written first and was
    // WORSE than the noise: `cgroup_limits_apply()` answers for the CLI's own
    // process, which on this host reports delegation while the members, running
    // inside the holder's userns, have none and say so. It silenced a warning
    // that was true. Only the process that actually tried can answer.
    super::util::silence_cgroup_warning();

    // The holder's init PID (host pid) — the peers `setns` its /proc/<pid>/ns/{ipc,uts}.
    let infra_pid = store.load(&first_name).ok().and_then(|c| c.pid);
    for mut opts in members {
        opts.pod_infra_pid = infra_pid;
        let member_name = opts
            .name
            .clone()
            .unwrap_or_else(|| format!("{name}-<unnamed>"));
        if let Err(e) = output::announced(&member_name, "📦", || {
            container::cmd_run(&images, &store, opts)
        }) {
            let _ = remove_pod(name, true);
            return Err(e);
        }
    }
    println!("pod/{name}: {count} container(s) sharing netns + IPC/UTS (ip {ip})");
    Ok(())
}

/// A pod's attach, released when the pod fails before its first member exists.
/// Without a member there is no record, and nothing else knows the address.
struct Attached<'a>(Option<(&'a str, &'a str)>);

impl Attached<'_> {
    fn keep(&mut self) {
        self.0 = None;
    }
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        if let Some((netns, ip)) = self.0 {
            infra::detach_container(netns, ip);
        }
    }
}

/// Why `stack apply` would refuse this Pod, before anything exists: the same
/// translation, plus the names its members would collide on (#1763).
pub(crate) fn spec_problem(doc: &ManifestDoc) -> Option<String> {
    let name = doc.metadata.name.as_str();
    let problem = || -> Result<()> {
        valid_pod_name(name)?;
        let spec: PodSpec = manifest::spec_of(doc)?;
        let mut seen = std::collections::BTreeSet::new();
        for c in spec.init_containers.iter().chain(&spec.containers) {
            if let Some(n) = c.name.as_deref().filter(|n| !seen.insert(*n)) {
                return Err(Error::Invalid(format!(
                    "Pod '{name}': two containers are named '{n}'"
                )));
            }
        }
        check_translation(
            name,
            doc.metadata.namespace.clone(),
            &spec,
            &pod_netns_name(name),
        )
    };
    problem().err().map(|e| e.to_string())
}

/// Runs every translation of `spec` that [`start_pod`] makes, for its refusals
/// alone: nothing exists yet and nothing is created.
fn check_translation(
    name: &str,
    namespace: Option<String>,
    spec: &PodSpec,
    netns: &str,
) -> Result<()> {
    let mut spec: PodSpec = serde_yaml::to_value(spec)
        .and_then(serde_yaml::from_value)
        .map_err(|e| Error::Invalid(format!("pod '{name}': {e}")))?;
    delonix_compute::pod::share_empty_dirs(name, &mut spec)?;
    let inits = std::mem::take(&mut spec.init_containers);
    container::pod_init_run_opts(name, namespace.clone(), inits, &spec, netns)?;
    container::pod_member_run_opts(name, namespace, spec, netns).map(drop)
}

/// Runs one init container to completion: `Ok` only on exit 0, and then its
/// record is removed. One that fails is KEPT, so `delonix logs <name>` can say
/// why; the next run removes a leftover of the same name before starting, so it
/// never collides with the retry.
fn run_init(
    images: &delonix_oci::ImageStore,
    store: &delonix_state::Store,
    pod: &str,
    cname: &str,
    opts: delonix_compute::RunOpts,
) -> Result<()> {
    if store.load(cname).is_ok() {
        container::cmd_rm(images, store, cname, true)?;
    }
    container::cmd_run(images, store, opts)?;
    let id = store.load(cname)?.id;
    match container::wait_for_exit(store, &id, &|| false)? {
        0 => container::cmd_rm(images, store, cname, true),
        n => Err(Error::Runtime {
            context: "pod",
            message: format!(
                "pod '{pod}': init container '{cname}' exited {n}, so the pod's containers were \
                 not started — `delonix logs {cname}` says why; the next apply removes it and \
                 runs it again"
            ),
        }),
    }
}

/// Whether a pod of this name exists — i.e. has at least one member carrying
/// its [`POD_LABEL`]. `container::cmd_run` uses it to turn a failed
/// `run --pod <name>` into an actionable error that names the declarative flow
/// when the pod simply is not there.
pub(crate) fn exists(store: &delonix_state::Store, pod: &str) -> bool {
    members_of(store, pod)
        .map(|m| !m.is_empty())
        .unwrap_or(false)
}

/// The pod's IPC/UTS holder PID — the init pid of its FIRST member (declaration
/// order). `None` when the pod has no member with a recorded pid yet.
/// `container::cmd_run` reads this so a `run --pod <name>` that ADDS a member to
/// an existing pod joins the same IPC/UTS/hostname instead of starting its own.
pub(crate) fn infra_pid_of(store: &delonix_state::Store, pod: &str) -> Option<i32> {
    members_of(store, pod).ok()?.first().and_then(|c| c.pid)
}

/// How long a restarting member waits for the pod's first member to be back: past
/// the longest pause its own restart policy takes between two tries (32 s).
const INFRA_BACK_WITHIN: std::time::Duration = std::time::Duration::from_secs(40);

/// The live init of the pod's first member, for `member`'s supervisor to join on a
/// policy restart. With a shared PID namespace the first member's death ends every
/// other one, and each came back pointing at the dead init and stayed down (#1763).
/// `None` when the first member is not coming back.
pub(crate) fn await_infra(store: &delonix_state::Store, member: &Container) -> Option<i32> {
    let pod = member.labels.get(POD_LABEL)?;
    let deadline = std::time::Instant::now() + INFRA_BACK_WITHIN;
    loop {
        let head = members_of(store, pod).ok()?.into_iter().next()?;
        match infra_answer(&head) {
            InfraAnswer::Up(pid) => return Some(pid),
            InfraAnswer::Gone => return None,
            InfraAnswer::Wait if std::time::Instant::now() >= deadline => return None,
            InfraAnswer::Wait => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

#[derive(Debug, PartialEq)]
enum InfraAnswer {
    Up(i32),
    Wait,
    Gone,
}

/// What a member waiting for the pod's first one reads off its record.
fn infra_answer(head: &Container) -> InfraAnswer {
    match head.pid {
        Some(pid) if head.is_live() => InfraAnswer::Up(pid),
        _ if head.stopped_by_user => InfraAnswer::Gone,
        _ if head.restart_policy.as_deref().is_none_or(|p| p == "no") => InfraAnswer::Gone,
        _ => InfraAnswer::Wait,
    }
}

/// `pod stop` — every member, newest first (an app member before the one that
/// holds the shared namespaces), SIGTERM then SIGKILL.
fn pod_stop(pod: &str, time: u64) -> Result<()> {
    let (_images, store) = open_stores()?;
    let members = members_of(&store, pod)?;
    if members.is_empty() {
        return Err(Error::NotFound(format!(
            "pod: {pod} (see `delonix get pods`)"
        )));
    }
    for c in members.iter().rev() {
        container::cmd_stop(&store, &c.id, time)?;
    }
    println!("pod/{pod}: stopped {} member(s)", members.len());
    Ok(())
}

/// `pod start` — every member, in declaration order (the IPC/UTS holder first).
fn pod_start(pod: &str) -> Result<()> {
    let (images, store) = open_stores()?;
    let members = members_of(&store, pod)?;
    if members.is_empty() {
        return Err(Error::NotFound(format!(
            "pod: {pod} (see `delonix get pods`)"
        )));
    }
    let (started, running) = start_members(
        &members,
        |c| container::already_running(&store, &c.id),
        |c| container::cmd_start(&images, &store, &c.id),
    )?;
    println!("{}", start_summary(pod, &started, &running));
    Ok(())
}

/// The member walk of `pod start`, in declaration order: a member that is
/// already up is left alone, every other one is started. Returns the names it
/// started and the names it found running.
///
/// `cmd_start` refuses a running container («already running»), and calling it
/// on every member made `pod start` fail at the first live one and never reach
/// the stopped members after it — the pod stayed half down with rc 1 (finding
/// `semantics-pod-start-partial`, 2026-12-08). Podman starts the stopped
/// members and answers 0; so does `cluster start` here (#807), with the same
/// [`container::already_running`] predicate. A member that should start and
/// does not still fails the command, at that member.
pub(crate) fn start_members(
    members: &[Container],
    mut is_up: impl FnMut(&Container) -> Result<bool>,
    mut start: impl FnMut(&Container) -> Result<()>,
) -> Result<(Vec<String>, Vec<String>)> {
    let (mut started, mut running) = (Vec::new(), Vec::new());
    for c in members {
        if is_up(c)? {
            running.push(c.name.clone());
            continue;
        }
        start(c)?;
        started.push(c.name.clone());
    }
    Ok((started, running))
}

/// The line `pod start` prints: how many members it started, and which ones it
/// left running — no count line when it started none. Pure.
fn start_summary(pod: &str, started: &[String], running: &[String]) -> String {
    match (started.is_empty(), running.is_empty()) {
        (_, true) => format!("pod/{pod}: started {} member(s)", started.len()),
        (true, false) => format!("pod/{pod}: already running: {}", running.join(", ")),
        (false, false) => format!(
            "pod/{pod}: started {} member(s); already running: {}",
            started.len(),
            running.join(", ")
        ),
    }
}

/// `pod restart` — stop (reverse) then start (forward), so the shared-namespace
/// holder is the last to go and the first to come back.
fn pod_restart(pod: &str, time: u64) -> Result<()> {
    let (images, store) = open_stores()?;
    let members = members_of(&store, pod)?;
    if members.is_empty() {
        return Err(Error::NotFound(format!(
            "pod: {pod} (see `delonix get pods`)"
        )));
    }
    for c in members.iter().rev() {
        container::cmd_stop(&store, &c.id, time)?;
    }
    for c in &members {
        container::cmd_start(&images, &store, &c.id)?;
    }
    println!("pod/{pod}: restarted {} member(s)", members.len());
    Ok(())
}

/// `pod exists` — Podman contract: print nothing, exit 0 when the pod has at
/// least one member, exit 1 when it does not. The exit is taken here rather than
/// returned as a `NotFound` because an error would print a diagnostic, and the
/// whole point of this verb is a silent, scriptable yes/no.
fn pod_exists(pod: &str) -> Result<()> {
    let (_images, store) = open_stores()?;
    if exists(&store, pod) {
        Ok(())
    } else {
        std::process::exit(1);
    }
}

/// `pod prune` — remove every pod with no running member (Docker/Podman
/// semantics: a stopped or empty pod only). Mirrors `container prune`/`volume
/// prune` for the confirmation and summary style; a pod with any Running or
/// Paused member is kept untouched.
fn pod_prune(force: bool) -> Result<()> {
    let (_images, store) = open_stores()?;
    let pods = pods_by_label(&store)?;
    let waiting = super::hibernate::waiting_for_a_packet(&store.list()?);
    let mut doomed = Vec::new();
    for (pod, mut members) in pods {
        // Asleep is not abandoned: its ports still answer.
        if members.iter().any(|c| waiting.contains(&c.id)) {
            continue;
        }
        let running = members.iter_mut().any(|c| {
            let _ = delonix_linux::reconcile_status(c);
            matches!(c.status, Status::Running | Status::Paused)
        });
        if !running {
            doomed.push(pod);
        }
    }
    // Nothing to take is said before any question: asking "Continue?" about an
    // empty set only to answer "nothing" afterwards is a prompt with no choice.
    if doomed.is_empty() {
        println!("{}", super::po::t("Nothing to remove."));
        return Ok(());
    }
    let preview = super::prune::listed(
        &super::prune::by_count(
            doomed.len(),
            super::po::t("1 stopped pod will be removed:"),
            super::po::tf(
                "{n} stopped pods will be removed:",
                &[("n", &doomed.len().to_string())],
            ),
        ),
        &doomed,
    );
    if !super::prune::confirm(
        force,
        super::po::t(
            "`pod prune` removes every stopped pod — pass --force to confirm when not on a terminal",
        ),
        Some(preview),
        super::po::t("Each pod's shared netns is torn down too. Continue? [y/N]"),
    )? {
        return Ok(());
    }
    let mut removed = 0usize;
    for pod in &doomed {
        // `--force` on `remove_pod` is for RUNNING members; a doomed pod has
        // none, so the plain path is correct and a still-running member (raced in
        // after the scan) is refused rather than killed.
        remove_pod(pod, false)?;
        removed += 1;
    }
    let mut tally = super::output::Tally::done();
    tally.add(super::po::t("stopped pods"), removed as u64);
    super::prune::print_freed(&tally, None);
    Ok(())
}

/// `pod kill` — send a signal to every member of each named pod, newest first
/// (an app member before the one that holds the shared namespaces), mirroring
/// `pod stop` but on the container kill/signal path.
fn pod_kill(pods: &[String], signal: &str) -> Result<()> {
    let (_images, store) = open_stores()?;
    for pod in pods {
        let members = members_of(&store, pod)?;
        if members.is_empty() {
            return Err(Error::NotFound(format!(
                "pod: {pod} (see `delonix get pods`)"
            )));
        }
        for c in members.iter().rev() {
            container::cmd_kill(&store, &c.id, signal)?;
        }
        println!("pod/{pod}: signalled {} member(s)", members.len());
    }
    Ok(())
}

/// `pod pause`/`pod unpause` — freeze (or thaw) every member of each named pod.
/// On pause the shared-namespace holder goes last (reverse order) so the app
/// members are frozen before the one they setns into; on unpause it comes back
/// first (declaration order), the same ordering `pod stop`/`pod start` use.
fn pod_pause(pods: &[String], frozen: bool) -> Result<()> {
    let (_images, store) = open_stores()?;
    for pod in pods {
        let members = members_of(&store, pod)?;
        if members.is_empty() {
            return Err(Error::NotFound(format!(
                "pod: {pod} (see `delonix get pods`)"
            )));
        }
        let ordered: Vec<&Container> = if frozen {
            members.iter().rev().collect()
        } else {
            members.iter().collect()
        };
        for c in ordered {
            container::cmd_freeze(&store, &c.id, frozen)?;
        }
        let verb = if frozen { "paused" } else { "unpaused" };
        println!("pod/{pod}: {verb} {} member(s)", members.len());
    }
    Ok(())
}

/// `pod stats` — live resource usage of every member of the named pods, as one
/// table. Delegates to `container stats` with the full member id list so the two
/// can never disagree about how CPU/memory/pids are measured.
fn pod_stats(pods: &[String]) -> Result<()> {
    let (_images, store) = open_stores()?;
    let mut ids = Vec::new();
    for pod in pods {
        let members = members_of(&store, pod)?;
        if members.is_empty() {
            return Err(Error::NotFound(format!(
                "pod: {pod} (see `delonix get pods`)"
            )));
        }
        ids.extend(members.into_iter().map(|c| c.id));
    }
    container::cmd_stats(&store, &ids)
}

/// `pod top` — processes of every member of the named pods. Each member's table
/// is printed under a heading naming it, so a multi-container pod is readable
/// (the same reason `pod create` announces one line per member).
fn pod_top(pods: &[String]) -> Result<()> {
    let (_images, store) = open_stores()?;
    for pod in pods {
        let members = members_of(&store, pod)?;
        if members.is_empty() {
            return Err(Error::NotFound(format!(
                "pod: {pod} (see `delonix get pods`)"
            )));
        }
        let prefix = format!("{pod}-");
        for c in &members {
            let short = c.name.strip_prefix(prefix.as_str()).unwrap_or(&c.name);
            println!("--- {pod}/{short} ---");
            container::cmd_top(&store, &c.id)?;
        }
    }
    Ok(())
}

/// `pod inspect` — JSON detail of each named pod and its members, as a JSON
/// array (like `docker inspect`). Reads the same derived state `describe` does:
/// membership from the label, the pod IP from the member label, status
/// reconciled live.
fn pod_inspect(pods: &[String]) -> Result<()> {
    let (_images, store) = open_stores()?;
    let mut out = Vec::new();
    for pod in pods {
        let mut members = members_of(&store, pod)?;
        if members.is_empty() {
            return Err(Error::NotFound(format!(
                "pod: {pod} (see `delonix get pods`)"
            )));
        }
        let netns = pod_netns_name(pod);
        let ip = pod_ip(&members, &netns);
        let prefix = format!("{pod}-");
        let member_json: Vec<serde_json::Value> = members
            .iter_mut()
            .map(|c| {
                let _ = delonix_linux::reconcile_status(c);
                let short = c.name.strip_prefix(prefix.as_str()).unwrap_or(&c.name);
                serde_json::json!({
                    "name": short,
                    "container": c.name,
                    "id": c.id,
                    "image": c.image,
                    "status": format!("{:?}", c.status),
                    "pid": c.pid,
                })
            })
            .collect();
        out.push(serde_json::json!({
            "name": pod,
            "namespace": members[0].namespace,
            "ip": (!ip.is_empty()).then_some(ip),
            "netns": netns,
            "containers": member_json,
        }));
    }
    output::print_json(&out)
}

/// The containers that belong to a pod (by the `delonix.io/pod` label), in the order
/// they were declared in `spec.containers` — see [`POD_INDEX_LABEL`] for why that has
/// to be said out loud.
pub(crate) fn members_of(store: &delonix_state::Store, pod: &str) -> Result<Vec<Container>> {
    let mut out: Vec<Container> = store
        .list()?
        .into_iter()
        .filter(|c| c.labels.get(POD_LABEL).map(|v| v == pod).unwrap_or(false))
        .collect();
    out.sort_by_key(member_order);
    Ok(out)
}

/// The pod seen as ONE firewall target (ADR-0069): the head member's record
/// wearing the identity of the shared netns — `id` is the netns name the chain is
/// keyed on, `ip` the pod's address. Returns `(head id, view)`, or `None` when
/// there is no such pod. The view is what policy code mutates; only its
/// `firewall` and `annotations` are written back to the head (where a pod's
/// ownership and last-applied already live).
pub(crate) fn pod_view(
    store: &delonix_state::Store,
    pod: &str,
) -> Result<Option<(String, Container)>> {
    let members = members_of(store, pod)?;
    let Some(head) = members.first() else {
        return Ok(None);
    };
    let netns = pod_netns_name(pod);
    let ip = pod_ip(&members, &netns);
    Ok(Some((head.id.clone(), as_pod_view(head, pod, &ip))))
}

/// The pure half of [`pod_view`].
pub(crate) fn as_pod_view(head: &Container, pod: &str, ip: &str) -> Container {
    let mut view = head.clone();
    view.id = pod_netns_name(pod);
    view.name = pod.to_string();
    view.ip = Some(ip.to_string());
    view.extra_networks.clear();
    view
}

/// The pod a netns name (`pod-<name>`) belongs to.
pub(crate) fn pod_of_netns(netns: &str) -> Option<&str> {
    netns.strip_prefix("pod-")
}

/// What to enforce on a pod's address: the persisted firewall of its head member
/// (a policy, or the hold) when there is one, else the namespace isolation alone.
fn pod_firewall_to_enforce(pod: &str, ns: &str) -> Option<delonix_model::records::ContainerFw> {
    let (_images, store) = open_stores().ok()?;
    let (_, view) = pod_view(&store, pod).ok().flatten()?;
    if view
        .annotations
        .contains_key(container::POLICY_HOLD_ANNOTATION)
    {
        return Some(container::policy_hold_firewall(ns));
    }
    view.firewall
}

/// Installs namespace isolation on a pod's SHARED netns address.
///
/// Pods were half-wired: `attach_container` above takes the namespace, so the
/// pod's IP DOES join `@dlxall`/`@dlxns_<ns>` — which means other namespaces'
/// containers already refuse new connections coming FROM the pod. What never
/// existed is the other direction. The isolation rules live in each workload's
/// OWN chain (`fw_chain_body`: the explicit rules, then the `@dlxall ct state
/// new drop` guardrail for other namespaces), and a pod had no chain at all, so nothing dropped traffic INTO
/// it. The boundary was open in exactly one direction, which is the same as
/// open.
///
/// Measured before the fix — three single-container pods on the default bridge:
///
/// ```text
///   podA(teamA) → podB(teamB)   REACHABLE   ← should be blocked
///   podA(teamA) → podA2(teamA)  reachable   ← correct
/// ```
///
/// with the holder's sets already correct (`@dlxall = {.2,.3,.4}`, teamA =
/// `{.2,.4}`, teamB = `{.3}`) and `@fwmap` **empty**. Membership was there;
/// enforcement was not.
///
/// Keyed by the pod's NETNS name rather than by a member container's id: the
/// netns is what holds the address, every member shares it, and the dataplane's
/// verdict map is keyed by IP — one entry is all it could hold anyway. The
/// teardown is already covered: `remove_pod` calls `detach_container`, which
/// sends `unfirewall <ip>`.
///
/// A pod whose isolation could not be installed does NOT run, and the attach of
/// its netns is undone — the rule is `delonix_compute::network::isolate_shared_netns`
/// (NaaS audit P0-3), reached here through the host's `WorkloadNetwork`, which is
/// what makes that rule testable without a holder.
pub(crate) fn apply_pod_namespace_isolation(netns: &str, ip: &str, ns: &str) -> Result<()> {
    let net = delonix_sdn::run_network::HostNetwork {
        state_root: super::util::state_root(),
        on_attached: &|_| Ok(()),
        register_expose: &|_, _, _, _| Ok(()),
    };
    // A pod that already carries a policy (or the hold) gets THAT back when its
    // netns is recreated — a holder respawn must not reopen it.
    if let Some(fw) = pod_of_netns(netns).and_then(|p| pod_firewall_to_enforce(p, ns)) {
        return delonix_sdn::infra::apply_firewall_all(netns, &[ip], &fw).map_err(|e| {
            Error::Runtime {
                context: "pod",
                message: format!(
                    "the pod's firewall could not be reapplied, so it was not started: {e}"
                ),
            }
        });
    }
    delonix_compute::network::isolate_shared_netns(&net, netns, ip, ns).map_err(|e| {
        Error::Runtime {
            context: "pod",
            message: format!(
                "namespace isolation '{ns}' not applied, the pod was not started: {e}"
            ),
        }
    })
}

pub(crate) fn remove_pod(name: &str, force: bool) -> Result<()> {
    let (images, store) = open_stores()?;
    let members = members_of(&store, name)?;
    if members.is_empty() {
        return Err(Error::NotFound(format!(
            "pod: {name} (see `delonix get pods`)"
        )));
    }
    // Remove each member, PROPAGATING failures (no silent success — the invariant).
    // Without `--force`, `cmd_rm` refuses a RUNNING container (docker semantics), so
    // a running pod needs `-f`. A member's `rm` does NOT tear down the shared netns
    // (it is `--net host` in its own record) — same contract the CRI relies on; the
    // netns is detached ONCE, below, and ONLY after every member is gone.
    //
    // A forced removal kills at once — unless the pod declared a
    // `terminationGracePeriodSeconds` (ADR-0123 D2): then each running member
    // gets that long after `SIGTERM` first, newest first like `pod stop`. A
    // stop that fails falls through to the forced `rm`, which still kills.
    if force {
        for c in members.iter().rev() {
            if let (Some(grace), Status::Running) = (c.stop_timeout, &c.status) {
                let _ = container::cmd_stop(&store, &c.id, grace);
            }
        }
    }
    let mut failed = Vec::new();
    for c in &members {
        if let Err(e) = container::cmd_rm(&images, &store, &c.name, force) {
            failed.push(format!("{}: {e}", c.name));
        }
    }
    if !failed.is_empty() {
        return Err(Error::Invalid(format!(
            "pod '{name}': {}/{} container(s) NOT removed ({}). Retry with `delonix delete pod {name} --force`.",
            failed.len(),
            members.len(),
            failed.join("; ")
        )));
    }
    // Now safe to tear down the shared netns (all members gone).
    let netns = pod_netns_name(name);
    infra::detach_container(&netns, &pod_ip(&members, &netns));
    remove_shared_empty_dirs(name, &members[0].namespace);
    println!(
        "pod/{name}: removed ({} container(s) + shared netns)",
        members.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Declarative reconciliation
// ---------------------------------------------------------------------------

/// Fields the reconciler compares for a `kind: Pod` with the machine. The rest
/// of the spec is compared with the one the pod was created from
/// ([`plan_uncompared`]).
///
/// **Nothing here converges hot.** A pod is N containers sharing one netns plus
/// IPC/UTS; changing a member's image, or the member list, or the network means
/// tearing the shared namespace down and rebuilding it — every member restarts
/// either way. Declaring that honestly as a `Replace` is better than an
/// `Update` that turns out to be a full recreate once it runs.
pub(crate) const RECONCILED_POD_FIELDS: &[&str] = &["containers", "network", "restartPolicy"];

/// `name=image` per member, sorted — the member list as one comparable value.
/// Sorted because the order of `spec.containers[]` does not change what the pod
/// IS (the shared netns is created once, before any member starts).
fn member_key(pairs: &mut [String]) -> String {
    pairs.sort();
    pairs.join(",")
}

/// Records that this stack owns the pod, and what it last applied.
///
/// Stamps EVERY member, not just the first. A pod has no record of its own —
/// membership is derived from a label — so the stamp has to live on the
/// containers; putting it on one member only would lose ownership the moment
/// that member is the one removed.
pub(crate) fn stamp(
    name: &str,
    stack: &str,
    fields: &std::collections::BTreeMap<String, String>,
    created: Option<&std::collections::BTreeMap<String, String>>,
    protected: bool,
) -> Result<()> {
    let (_images, store) = open_stores()?;
    let created = created.map(super::reconcile::encode_last_applied);
    for c in members_of(&store, name)? {
        store.update(&c.id, |cur| {
            cur.labels
                .insert(super::reconcile::STACK_LABEL.into(), stack.to_string());
            if protected {
                cur.labels
                    .insert(super::reconcile::PROTECT.into(), "true".into());
            }
            cur.labels
                .insert(super::reconcile::MANAGED_BY.into(), "delonix".into());
            super::reconcile::stamp_annotations(&mut cur.annotations, fields, k::POD);
            if let Some(created) = &created {
                cur.annotations
                    .insert(super::conditions::CREATED_SPEC.into(), created.clone());
            }
            true
        })?;
    }
    Ok(())
}

pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: super::container::PodSpec = manifest::spec_of(doc)?;
    let mut f = BTreeMap::new();
    let mut members: Vec<String> = spec
        .containers
        .iter()
        .enumerate()
        // The SAME fallback `pod_member_run_opts` uses when a member has no
        // name. Reproducing it here is what makes an unchanged pod diff to
        // nothing; inventing another one would report drift forever.
        .map(|(i, c)| {
            let member = c.name.clone().unwrap_or_else(|| format!("c{i}"));
            format!("{member}={}", c.image)
        })
        .collect();
    f.insert("containers".into(), member_key(&mut members));
    f.insert("network".into(), spec.network.clone());
    // Stamp the CANONICAL policy, not the manifest literal: the observed value
    // is the engine's own (`always`), so stamping `Always` would diff forever
    // (BUG-0009). Same mapping the Pod lowering uses — one source of truth.
    f.insert(
        "restartPolicy".into(),
        delonix_compute::pod::canonical_restart_policy(&spec.restart_policy).to_string(),
    );
    Ok(super::reconcile::Desired {
        kind: k::POD.into(),
        name: doc.metadata.name.clone(),
        fields: f,
        converges: true,
        ownable: true,
    })
}

/// Pod spec fields whose change alters nothing about an existing pod: `detach`
/// is the creator's invocation mode, `dependsOn` orders one apply, and
/// `tolerations` are read by a scheduler above the node.
const NOT_POD_STATE: &[&str] = &["detach", "dependsOn", "tolerations"];

/// The declared fields [`RECONCILED_POD_FIELDS`] leaves out, a member's under
/// `containers.<member>.<field>`.
///
/// They cannot be compared with the machine (a member's record holds `env` and
/// `command` merged with the image's), so what is compared is the declaration
/// against the one the pod was created from ([`super::conditions::CREATED_SPEC`]).
/// Only a digest of each value is kept: the plan names the field, and the record
/// does not gain another copy of an `env` that may hold a password.
fn declared_uncompared(doc: &ManifestDoc) -> super::conditions::Declared {
    let filled = spec_with_defaults(doc).unwrap_or_else(|_| doc.spec.clone());
    super::conditions::Declared {
        values: uncompared_digests(&filled),
        written: uncompared_digests(&doc.spec).into_keys().collect(),
    }
}

fn uncompared_digests(spec: &serde_yaml::Value) -> BTreeMap<String, String> {
    use super::conditions::uncompared_values;
    let mut out = uncompared_values(
        &without_empty_nested(spec),
        RECONCILED_POD_FIELDS,
        &[],
        NOT_POD_STATE,
    );
    let members = spec.get("containers").and_then(|v| v.as_sequence());
    for (i, m) in members.into_iter().flatten().enumerate() {
        // The same fallback as `desired`.
        let member = m
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("c{i}"));
        // `name=image` is what the `containers` field compares.
        for (field, value) in
            uncompared_values(&without_empty_nested(m), &["name", "image"], &[], &[])
        {
            out.insert(format!("containers.{member}.{field}"), value);
        }
    }
    for value in out.values_mut() {
        *value = short_digest(value);
    }
    out
}

fn short_digest(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(value.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// `spec` without the null and empty entries INSIDE each of its values.
///
/// An optional key a later version adds to a nested block (a volume, a probe)
/// serializes as null or empty when nobody wrote it. Left in, it would change
/// the digest of every such block, and the upgrade would ask to recreate pods
/// nobody edited. The top-level keys stay as they are: `knows: []` and no
/// `knows` are different requests, and `uncompared_state` already tolerates a
/// top-level key only one version knows.
fn without_empty_nested(spec: &serde_yaml::Value) -> serde_yaml::Value {
    use serde_yaml::Value;
    fn is_empty(v: &Value) -> bool {
        match v {
            Value::Null => true,
            Value::Sequence(s) => s.is_empty(),
            Value::Mapping(m) => m.is_empty(),
            _ => false,
        }
    }
    fn prune(v: &Value) -> Value {
        match v {
            Value::Mapping(m) => Value::Mapping(
                m.iter()
                    .map(|(k, v)| (k.clone(), prune(v)))
                    .filter(|(_, v)| !is_empty(v))
                    .collect(),
            ),
            Value::Sequence(s) => Value::Sequence(s.iter().map(prune).collect()),
            other => other.clone(),
        }
    }
    match spec {
        Value::Mapping(m) => Value::Mapping(m.iter().map(|(k, v)| (k.clone(), prune(v))).collect()),
        other => other.clone(),
    }
}

/// What to record as [`super::conditions::CREATED_SPEC`] when a stack apply
/// creates this pod.
pub(crate) fn created_spec_of(doc: &ManifestDoc) -> BTreeMap<String, String> {
    declared_uncompared(doc).values
}

/// Every pod's [`super::conditions::CREATED_SPEC`], by name, read off its first
/// member like the rest of what the reconciler knows about a pod.
pub(crate) fn created_specs() -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    let (_images, store) = open_stores()?;
    Ok(pods_by_label(&store)?
        .into_iter()
        .filter_map(|(pod, members)| {
            let raw = members
                .first()?
                .annotations
                .get(super::conditions::CREATED_SPEC)?;
            Some((pod, super::reconcile::decode_last_applied(raw)?))
        })
        .collect())
}

/// The uncompared fields that changed since the pod was created, as cold diffs
/// between the two digests.
pub(crate) fn changed_since_created(
    doc: &ManifestDoc,
    created: &BTreeMap<String, String>,
) -> Vec<super::reconcile::FieldDiff> {
    use super::conditions::Uncompared;
    let declared = declared_uncompared(doc);
    let Uncompared::Changed(fields) = super::conditions::uncompared_state(&declared, Some(created))
    else {
        return Vec::new();
    };
    fields
        .into_iter()
        .map(|field| super::reconcile::FieldDiff {
            from: created.get(&field).cloned(),
            to: declared.values.get(&field).cloned(),
            field,
            hot: false,
            reboot: false,
        })
        .collect()
}

/// Puts the fields the reconciler does not compare into an existing pod's
/// planned change.
///
/// Editing a member's `command`, `env`, `resources` or volumes used to plan `=`:
/// `apply` answered 0, a drift gate stayed green and a GitOps pass recorded the
/// commit as in sync while the old process kept running (#1791). A change is a
/// `Replace`, like a change of image: a pod converges nothing live.
///
/// A pod with no record (created by hand, or by an older version) is never
/// planned as a `Replace` for it. An upgrade must not ask to recreate every pod
/// of the node, so it gets the condition a Container gets.
pub(crate) fn plan_uncompared(
    change: &mut super::reconcile::Change,
    doc: &ManifestDoc,
    created: Option<&BTreeMap<String, String>>,
    ignore: Option<&std::collections::BTreeSet<String>>,
) {
    use super::conditions::{Condition, Uncompared};
    use super::reconcile::Action;
    if !matches!(
        change.action,
        Action::NoOp | Action::Adopt | Action::Update | Action::Replace
    ) {
        return;
    }
    let Some(created) = created else {
        let Uncompared::Unverifiable(fields) =
            super::conditions::uncompared_state(&declared_uncompared(doc), None)
        else {
            return;
        };
        if change.action != Action::Replace {
            change.conditions.push(Condition::bad(
                "Converged",
                "FieldsUnverifiable",
                super::po::tf(
                    "declared and not verifiable on an existing pod: {fields} — it carries no record of the spec it was created with (created by hand, or by an older version). Recreate it (`--replace Pod/{name}`) to be sure",
                    &[
                        ("fields", &fields.join(", ")),
                        ("name", &doc.metadata.name),
                    ],
                ),
            ));
        }
        return;
    };
    let mut diffs = changed_since_created(doc, created);
    diffs.retain(|d| !ignore.is_some_and(|i| i.contains(&d.field)));
    if diffs.is_empty() {
        return;
    }
    change.action = Action::Replace;
    change.changed = change.action.is_change();
    change
        .cold_fields
        .extend(diffs.iter().map(|d| d.field.clone()));
    // English, like every `reason`: it is part of the `-o json` payload.
    change.reason = Some(format!(
        "does not converge hot: {}",
        change.cold_fields.join(", ")
    ));
    change.diffs.extend(diffs);
}

/// The network a pod was declared on, as the reconciler compares it.
fn declared_network_of(members: &[Container]) -> String {
    members
        .first()
        .and_then(|c| c.labels.get(POD_NETWORK_LABEL).cloned())
        .or_else(|| members.first().and_then(|c| c.net_mode.clone()))
        .unwrap_or_else(|| "host".into())
}

pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    let (_images, store) = open_stores()?;
    let pods = pods_by_label(&store)?;
    Ok(pods
        .into_iter()
        .map(|(pod, members)| {
            let mut names: Vec<String> = members
                .iter()
                // A member's container name is `<pod>-<member>` (see
                // `pod_member_run_opts`); the manifest names the MEMBER, so the
                // prefix has to come off or every pod diffs against itself.
                .map(|c| {
                    let short = c.name.strip_prefix(&format!("{pod}-")).unwrap_or(&c.name);
                    format!("{short}={}", c.image)
                })
                .collect();
            let mut f = BTreeMap::new();
            f.insert("containers".into(), member_key(&mut names));
            // The declared network when the member carries it; a pod created before
            // the label existed falls back to what its record says (`host`).
            f.insert("network".into(), declared_network_of(&members));
            f.insert(
                "restartPolicy".into(),
                members
                    .first()
                    .and_then(|c| c.restart_policy.clone())
                    .unwrap_or_else(|| "no".into()),
            );
            // Ownership and last-applied live on the FIRST member: a pod has no
            // record of its own (membership is derived from the label), so
            // there is nowhere else to put them. `create_pod` stamps every
            // member, so any of them would do — but «the first» only names ONE
            // member because `pods_by_label` sorts by the declared order. It
            // used to name whichever one `read_dir` returned first (ACH-011,
            // [`POD_INDEX_LABEL`]), and this comment claimed a determinism it
            // did not have.
            let head = members.first();
            super::reconcile::Actual {
                kind: k::POD.into(),
                name: pod,
                fields: f,
                owner: head.and_then(|c| c.labels.get(super::reconcile::STACK_LABEL).cloned()),
                last_applied: head
                    .and_then(|c| c.annotations.get(super::reconcile::LAST_APPLIED))
                    .and_then(|raw| super::reconcile::decode_last_applied(raw)),
                protect: head.is_some_and(|c| c.labels.contains_key(super::reconcile::PROTECT)),
            }
        })
        .collect())
}

/// `pod ls -o json` row (ADR-0005): running/total as numbers (not `"1/2"`), ip nullable.
#[derive(serde::Serialize)]
struct PodLsRow {
    name: String,
    /// The pod's namespace, read off its MEMBERS: `pod_member_run_opts` stamps
    /// the pod's onto every one of them, so any member answers for the pod.
    namespace: String,
    running: usize,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    ip: Option<String>,
    status: String,
    /// The earliest member's creation instant — a pod has no `created_unix`
    /// of its own, and the oldest member is the one that first stood up the
    /// shared netns.
    created_unix: u64,
}

/// The one word `pod ls` says about a pod. `running` counts the paused members too.
fn pod_status(total: usize, running: usize, paused: usize, asleep: bool) -> &'static str {
    match running {
        // Stopped by the engine and one packet away from running: «Stopped» would
        // send an operator to start what needs no starting.
        0 if total > 0 && asleep => "Asleep",
        0 if total > 0 => "Stopped",
        // Only when nothing in it runs, as `pod pause` leaves it (#1763).
        n if n == total && paused == total && total > 0 => "Paused",
        n if n == total => "Running",
        _ => "Degraded",
    }
}

/// The generic `get pods`'s only implementation of "list" — `pod ls` as a
/// dedicated CLI leaf was cut (B7): identical to `get pods [-n <ns>]` in
/// every respect, once `get` gained the `--namespace` filter this needed to
/// stop being the ONLY way to filter a pod listing by namespace.
pub(crate) fn ls(format: output::OutputFormat, namespace: Option<&str>) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    let (_images, store) = open_stores()?;
    let pods = pods_by_label(&store)?;
    let mut rows = Vec::new();
    for (pod, mut members) in pods {
        let mut running = 0;
        for c in members.iter_mut() {
            let _ = delonix_linux::reconcile_status(c);
            if matches!(c.status, Status::Running | Status::Paused) {
                running += 1;
            }
        }
        let ip = pod_ip(&members, &pod_netns_name(&pod));
        let paused = members
            .iter()
            .filter(|c| c.status == Status::Paused)
            .count();
        let asleep = members.iter().any(|c| c.hibernated_bytes.is_some());
        let status = pod_status(members.len(), running, paused, asleep);
        let created_unix = members.iter().map(|c| c.created_unix).min().unwrap_or(0);
        rows.push(PodLsRow {
            namespace: members
                .first()
                .map(|c| c.namespace.clone())
                .unwrap_or_default(),
            name: pod,
            running,
            total: members.len(),
            ip: (!ip.is_empty()).then_some(ip),
            status: status.to_string(),
            created_unix,
        });
    }
    // BEFORE the format branch — a `--namespace` that narrows the table and
    // leaves the JSON alone is a flag that works in one output and not the other.
    if let Some(ns) = namespace {
        rows.retain(|r| {
            let owner = if r.namespace.is_empty() {
                "default"
            } else {
                &r.namespace
            };
            owner == ns
        });
    }
    if format == output::OutputFormat::Json {
        return output::print_json(&rows);
    }
    let mut t = output::Table::new(&["POD", "CONTAINERS", "IP", "STATUS", "AGE", "NAMESPACE"]);
    for r in rows {
        t.row(vec![
            r.name,
            format!("{}/{}", r.running, r.total),
            r.ip.unwrap_or_else(|| "-".to_string()),
            r.status,
            output::fmt_age(r.created_unix),
            output::namespace_cell(&r.namespace, namespace.is_some()),
        ]);
    }
    t.drop_uninformative().print();
    Ok(())
}

pub(crate) fn describe(names: &[String]) -> Result<()> {
    let (_images, store) = open_stores()?;
    for name in names {
        let mut members = members_of(&store, name)?;
        if members.is_empty() {
            return Err(Error::NotFound(format!(
                "pod: {name} (see `delonix get pods`)"
            )));
        }
        let mut d = output::Describe::new();
        d.field(k::POD, name);
        d.field("Namespace", &members[0].namespace);
        d.field("IP", pod_ip(&members, &pod_netns_name(name)));
        d.field("Netns", pod_netns_name(name));
        let held: Vec<&str> = members
            .iter()
            .flat_map(|c| c.pod_activation.iter().map(|p| p.public.as_str()))
            .collect();
        if !held.is_empty() {
            d.field("Activation", held.join(", "));
        }
        d.print();
        let mut t = output::Table::new(&["CONTAINER", "IMAGE", "STATUS"]);
        let prefix = format!("{name}-");
        for c in members.iter_mut() {
            let _ = delonix_linux::reconcile_status(c);
            let short = c.name.strip_prefix(prefix.as_str()).unwrap_or(&c.name);
            t.row(vec![
                short.to_string(),
                c.image.clone(),
                format!("{:?}", c.status),
            ]);
        }
        t.print();
    }
    Ok(())
}

/// The pod's containers, and the ONE the caller means: `--container <short>` by
/// exact `<pod>-<short>` name, or the pod's first member when omitted. Shared by
/// `logs`/`exec`/`cp`/`attach` so the "no such pod"/"pod has no container" pair
/// exists in one place instead of a fourth copy.
///
/// «First member» means the first in `spec.containers`, and it means it because
/// [`members_of`] sorts by [`POD_INDEX_LABEL`]. Before that label existed this
/// line was a promise the code did not keep (ACH-011): it returned whichever
/// member the filesystem listed first, so the same manifest resolved to a
/// different container on a different root. Explicit `--container` was always
/// correct and is untouched.
fn resolve_target(
    store: &delonix_state::Store,
    pod: &str,
    container_short: Option<&str>,
) -> Result<Container> {
    let members = members_of(store, pod)?;
    if members.is_empty() {
        return Err(Error::NotFound(format!(
            "pod: {pod} (see `delonix get pods`)"
        )));
    }
    match container_short {
        Some(short) => members
            .into_iter()
            .find(|c| c.name == format!("{pod}-{short}"))
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "pod '{pod}' has no container '{short}' (see `delonix describe pod {pod}`)"
                ))
            }),
        None => Ok(members.into_iter().next().unwrap()),
    }
}

#[allow(clippy::too_many_arguments)]
fn exec(
    pod: &str,
    container_short: Option<&str>,
    interactive: bool,
    tty: bool,
    env: &[String],
    workdir: Option<&str>,
    user: Option<&str>,
    command: &[String],
) -> Result<()> {
    let (images, store) = open_stores()?;
    let target = resolve_target(&store, pod, container_short)?;
    container::cmd_exec(
        &images,
        &store,
        &target.name,
        false, // `pod exec` stays foreground; `-d` is a `container exec` flag
        interactive,
        tty,
        env,
        &[], // `pod exec` has no `--env-file`; only `-e` is plumbed through
        workdir,
        user,
        false, // `pod exec` is never privileged — inherits the container's profile
        command,
    )
}

fn attach(pod: &str, container_short: Option<&str>, interactive: bool) -> Result<()> {
    let (images, store) = open_stores()?;
    let target = resolve_target(&store, pod, container_short)?;
    container::cmd_attach(&images, &store, &target.name, interactive)
}

/// Copies host↔pod-member. Exactly one of `src`/`dst` is `<pod>:/path`: that side
/// is rewritten to `<member-name>:/path` (the pod's real container in the store),
/// then delegated to `container::cmd_cp` unmodified — its own "exactly one side"
/// validation applies to the rewritten strings, so nothing new is validated here.
fn cp(container_short: Option<&str>, src: &str, dst: &str) -> Result<()> {
    let (images, store) = open_stores()?;
    let rewrite = |arg: &str| -> Result<String> {
        match container::split_cp_arg(arg) {
            Some((pod, path)) => {
                let target = resolve_target(&store, &pod, container_short)?;
                Ok(format!("{}:{path}", target.name))
            }
            None => Ok(arg.to_string()),
        }
    };
    let new_src = rewrite(src)?;
    let new_dst = rewrite(dst)?;
    container::cmd_cp(&images, &store, &new_src, &new_dst)
}

/// Parses `hostPort[:podPort]` — the same convention `kubectl port-forward`
/// uses: no remote host (this always binds `127.0.0.1`), and `podPort` defaults
/// to the same number as `hostPort` when omitted. Pure, no I/O.
fn parse_port_forward_spec(spec: &str) -> Result<(u16, u16)> {
    let (host, target) = spec.split_once(':').unwrap_or((spec, spec));
    let parse_one = |s: &str| -> Result<u16> {
        s.parse::<u16>().map_err(|_| {
            Error::Invalid(format!(
                "invalid port forward spec '{spec}': '{s}' is not a valid port"
            ))
        })
    };
    Ok((parse_one(host)?, parse_one(target)?))
}

/// `pod port-forward <pod> <hostPort>[:<podPort>]...` — a host↔pod-netns relay,
/// the imperative sibling of `container run --net <network>`/`--pod`: it reuses
/// the exact same [`infra::join_argv`] prefix those already use to enter a
/// netns without new privilege, it just runs a byte-relay instead of the
/// container's own command.
///
/// Foreground, like `kubectl port-forward`: blocks until Ctrl-C (closing the
/// listeners frees the ports; there is no graceful-shutdown state to save).
/// Each accepted connection spawns its own hidden `__netnsconnect <podPort>`
/// process INSIDE the pod's netns, with the accepted socket wired as BOTH its
/// stdin and stdout (one TCP socket serves both directions) — so N concurrent
/// connections to the same `hostPort` are independent processes, never sharing
/// state, and one being slow never blocks another.
fn port_forward(pod: &str, ports: &[String]) -> Result<()> {
    let (_, store) = open_stores()?;
    if members_of(&store, pod)?.is_empty() {
        return Err(Error::NotFound(format!(
            "pod: {pod} (see `delonix get pods`)"
        )));
    }
    let netns = pod_netns_name(pod);
    let specs: Vec<(u16, u16)> = ports
        .iter()
        .map(|s| parse_port_forward_spec(s))
        .collect::<Result<_>>()?;

    let exe = delonix_node::own_exe().map_err(|e| Error::Runtime {
        context: "current_exe",
        message: e.to_string(),
    })?;

    // Bind every listener BEFORE printing anything or spawning a single
    // thread — a port already in use has to fail the whole command up front,
    // not leave earlier ports silently forwarding while a later one errors.
    let mut listeners = Vec::with_capacity(specs.len());
    for &(host_port, pod_port) in &specs {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", host_port)).map_err(|e| Error::Runtime {
                context: "port-forward bind",
                message: format!("127.0.0.1:{host_port}: {e}"),
            })?;
        listeners.push((listener, host_port, pod_port));
    }

    for (_, host_port, pod_port) in &listeners {
        println!(
            "{}",
            super::po::tf(
                "Forwarding from 127.0.0.1:{host_port} -> {pod_port}",
                &[
                    ("host_port", &host_port.to_string()),
                    ("pod_port", &pod_port.to_string()),
                ],
            )
        );
    }

    let handles: Vec<_> = listeners
        .into_iter()
        .map(|(listener, _host_port, pod_port)| {
            let netns = netns.clone();
            let exe = exe.clone();
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(stream) = conn else { continue };
                    let netns = netns.clone();
                    let exe = exe.clone();
                    std::thread::spawn(move || {
                        let _ = relay_one(&exe, &netns, pod_port, stream);
                    });
                }
            })
        })
        .collect();
    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

/// One forwarded connection: enters the pod's netns via [`infra::join_argv`]
/// and runs the hidden `__netnsconnect <podPort>` verb with the accepted
/// socket as its stdin AND stdout. Blocks until that process exits (i.e. until
/// the connection closes on either side) — called from its own thread, so it
/// never blocks the accept loop or another connection.
fn relay_one(
    exe: &std::path::Path,
    netns: &str,
    pod_port: u16,
    stream: std::net::TcpStream,
) -> Result<()> {
    let prefix = infra::join_argv(netns).ok_or_else(|| Error::Runtime {
        context: "join_argv",
        message: super::po::t("ingress infra is down — no holder to enter").into(),
    })?;
    let stdin_side = stream.try_clone().map_err(|e| Error::Runtime {
        context: "port-forward",
        message: e.to_string(),
    })?;
    let mut child = std::process::Command::new(&prefix[0])
        .args(&prefix[1..])
        .arg(exe)
        .args(["__netnsconnect", &pod_port.to_string()])
        .stdin(std::process::Stdio::from(std::os::fd::OwnedFd::from(
            stdin_side,
        )))
        .stdout(std::process::Stdio::from(std::os::fd::OwnedFd::from(
            stream,
        )))
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| Error::Runtime {
            context: "port-forward spawn",
            message: e.to_string(),
        })?;
    let _ = child.wait();
    Ok(())
}

/// `__netnsconnect <port>` — hidden verb, intercepted before clap in `main`
/// (same idiom as `netns run`/`__rmtree`) and run INSIDE a pod's netns via
/// [`relay_one`] above. Connects to `127.0.0.1:<port>` (any pod member
/// listening there is reachable over the pod's own loopback, the same
/// semantics a real Kubernetes Pod gives its containers) and relays bytes
/// between that connection and its own stdin/stdout. A short-lived process,
/// one per forwarded connection — not a persistent server, no `tokio`.
pub fn netnsconnect(port_str: &str) -> Result<()> {
    let port: u16 = port_str
        .parse()
        .map_err(|_| Error::Invalid(format!("__netnsconnect: invalid port '{port_str}'")))?;
    let stream = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|e| Error::Runtime {
        context: "__netnsconnect connect",
        message: format!("127.0.0.1:{port}: {e}"),
    })?;
    let mut reader = stream.try_clone().map_err(|e| Error::Runtime {
        context: "__netnsconnect",
        message: e.to_string(),
    })?;
    let mut writer = stream;
    let to_local = std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let _ = std::io::copy(&mut stdin, &mut writer);
        let _ = writer.shutdown(std::net::Shutdown::Write);
    });
    let mut stdout = std::io::stdout();
    let _ = std::io::copy(&mut reader, &mut stdout);
    let _ = to_local.join();
    Ok(())
}

#[cfg(test)]
mod dependency_order_tests {
    /// ADR-0127: a Pod comes after every Pod it `dependsOn`, all instances of
    /// a replicated one included; the manifest order is kept otherwise.
    #[test]
    fn a_dependant_comes_after_every_instance_of_what_it_waits_for() {
        let docs = super::manifest::load_str(
            "apiVersion: delonix.io/v1\nkind: Pod\nmetadata: { name: app }\nspec:\n  containers: [{ image: alpine }]\n  dependsOn: [{ pod: db, condition: Ready }, { pod: cache, condition: Started }]\n---\n\
             apiVersion: delonix.io/v1\nkind: Pod\nmetadata: { name: other }\nspec:\n  containers: [{ image: alpine }]\n---\n\
             apiVersion: delonix.io/v1\nkind: Pod\nmetadata: { name: db }\nspec:\n  replicas: 2\n  containers: [{ image: alpine }]\n---\n\
             apiVersion: delonix.io/v1\nkind: Pod\nmetadata: { name: cache }\nspec:\n  containers: [{ image: alpine }]\n  dependsOn: [{ pod: db, condition: Ready }]\n",
            "t",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let refs: Vec<&super::ManifestDoc> = docs.iter().collect();
        let order: Vec<&str> = super::dependency_order(&refs)
            .iter()
            .map(|d| d.metadata.name.as_str())
            .collect();
        assert_eq!(order, vec!["other", "db-0", "db-1", "cache", "app"]);
    }
}

#[cfg(test)]
mod tests {
    /// H7: two LONG pod names that share a prefix now get distinct holder
    /// netns names, so they coexist. What is still refused is the pair the
    /// legacy-name fallback could confuse: one of them short, or the other
    /// still living under its truncated name.
    #[test]
    fn a_pod_reads_paused_only_when_nothing_in_it_runs() {
        assert_eq!(super::pod_status(2, 2, 2, false), "Paused");
        assert_eq!(super::pod_status(2, 2, 1, false), "Running");
        assert_eq!(super::pod_status(2, 1, 1, false), "Degraded");
        assert_eq!(super::pod_status(2, 0, 0, true), "Asleep");
        assert_eq!(super::pod_status(2, 0, 0, false), "Stopped");
    }

    #[test]
    fn a_member_waits_only_for_a_first_member_that_comes_back() {
        use super::InfraAnswer::{Gone, Wait};
        let mut head = delonix_compute::Container::new(
            "i".into(),
            "p-a".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        assert_eq!(super::infra_answer(&head), Gone);
        head.restart_policy = Some("always".into());
        assert_eq!(super::infra_answer(&head), Wait);
        head.stopped_by_user = true;
        assert_eq!(super::infra_answer(&head), Gone);
    }

    #[test]
    fn validate_refuses_the_pods_create_refuses() {
        let doc = |spec: &str| -> super::ManifestDoc {
            serde_yaml::from_str(&format!(
                "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: {{name: p}}\nspec: {spec}"
            ))
            .unwrap()
        };
        let none = super::spec_problem(&doc("{containers: []}")).unwrap();
        assert!(none.contains("containers is empty"), "{none}");
        let twice = "{containers: [{name: a, image: x}, {name: a, image: x}]}";
        assert!(super::spec_problem(&doc(twice)).unwrap().contains("'a'"));
        let fine = "{containers: [{name: a, image: x}, {name: b, image: x}]}";
        assert_eq!(super::spec_problem(&doc(fine)), None);
    }

    #[test]
    fn only_a_pair_the_legacy_fallback_could_confuse_is_refused() {
        // Every existing pod resolves to its new (hashed) name.
        let new_style = |id: &str| format!("new:{id}");
        let existing = vec!["frontend-a".to_string(), "db".to_string()];
        assert_eq!(
            super::netns_collision("frontend-b", &existing, &new_style),
            None
        );
        assert_eq!(
            super::netns_collision("frontend-a", &existing, &new_style),
            None
        );
        assert_eq!(super::netns_collision("dbx", &existing, &new_style), None);

        // A short pod is `pod-<name>` under either rule.
        let with_short = vec!["frontend".to_string()];
        assert_eq!(
            super::netns_collision("frontend-b", &with_short, &new_style),
            Some("frontend")
        );
        let with_long = vec!["frontend-b".to_string()];
        assert_eq!(
            super::netns_collision("frontend", &with_long, &new_style),
            Some("frontend-b")
        );

        // A pod from before the change still lives under its truncated name.
        let legacy = |id: &str| delonix_sdn::infra::sanitize(id);
        assert_eq!(
            super::netns_collision("frontend-b", &existing, &legacy),
            Some("frontend-a")
        );
    }

    #[test]
    fn a_pods_declared_network_is_read_back_from_its_label_not_from_the_members_host_mode() {
        let mut c = delonix_compute::Container::new(
            "x".into(),
            "p-a".into(),
            "alpine".into(),
            vec![],
            "0".into(),
        );
        c.net_mode = Some("host".into());
        c.labels.insert(POD_LABEL.into(), "p".into());
        c.labels.insert(POD_NETWORK_LABEL.into(), "appnet".into());
        assert_eq!(declared_network_of(std::slice::from_ref(&c)), "appnet");
        // A pod created before the label existed keeps reading what its record says.
        c.labels.remove(POD_NETWORK_LABEL);
        assert_eq!(declared_network_of(std::slice::from_ref(&c)), "host");
        assert_eq!(declared_network_of(&[]), "host");
    }

    #[test]
    fn the_same_pod_name_in_another_namespace_is_a_conflict() {
        assert!(check_pod_namespace("p", "default", "").is_ok());
        assert!(check_pod_namespace("p", "teamA", "teama").is_ok());
        let e = check_pod_namespace("p", "teamB", "teamA").unwrap_err();
        assert!(e.to_string().contains("already exists"), "{e}");
    }
    use super::*;

    #[test]
    fn parse_port_forward_spec_defaults_pod_port_to_host_port() {
        assert_eq!(parse_port_forward_spec("8080").unwrap(), (8080, 8080));
    }

    #[test]
    fn parse_port_forward_spec_reads_hostport_colon_podport() {
        assert_eq!(parse_port_forward_spec("18080:80").unwrap(), (18080, 80));
    }

    #[test]
    fn parse_port_forward_spec_rejects_non_numeric_or_out_of_range() {
        assert!(parse_port_forward_spec("abc").is_err());
        assert!(parse_port_forward_spec("8080:abc").is_err());
        assert!(parse_port_forward_spec("70000").is_err());
        assert!(parse_port_forward_spec("8080:70000").is_err());
    }

    /// Regression: `spec.network` was parsed and ignored — `create_pod` passed a hardcoded
    /// `ingress`, so a pod asking for a custom network came up on the default bridge in
    /// silence (`docs/discovery/46_GAPS_ENCONTRADOS.md` §4.4). The custom name is the whole
    /// point of the field; `host`/`none` keep meaning the default bridge because a pod IS a
    /// shared netns and `host` is the field's own default.
    #[test]
    fn a_pods_spec_network_actually_picks_the_network() {
        assert_eq!(pod_network("kaeso-net"), "kaeso-net");
        assert_eq!(pod_network("  kaeso-net  "), "kaeso-net");
        for default_ish in ["", "host", "none"] {
            assert_eq!(
                pod_network(default_ish),
                "ingress",
                "`{default_ish}` has to keep meaning the default bridge"
            );
        }
    }

    fn pod_doc(spec: &str) -> super::ManifestDoc {
        serde_yaml::from_str(&format!(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: {{ name: p }}\nspec: {spec}\n"
        ))
        .unwrap()
    }

    /// The change an existing, owned pod gets when nothing compared differs.
    fn planned(
        doc: &super::ManifestDoc,
        created: Option<&BTreeMap<String, String>>,
        ignore: &[&str],
    ) -> crate::cmd::reconcile::Change {
        use crate::cmd::reconcile;
        let d = super::desired(doc).unwrap();
        let a = reconcile::Actual {
            kind: d.kind.clone(),
            name: d.name.clone(),
            fields: d.fields.clone(),
            owner: Some("s".into()),
            last_applied: Some(d.fields.clone()),
            protect: false,
        };
        let mut c = reconcile::plan(&[d], &[a], "s").remove(0);
        let ignore = ignore.iter().map(|s| s.to_string()).collect();
        super::plan_uncompared(&mut c, doc, created, Some(&ignore));
        c
    }

    const BASE: &str =
        "{ containers: [{ name: w, image: b, command: [sleep, '900'], env: [{ name: A, value: '1' }] }] }";

    /// #1791: every one of these planned `=` and `apply` answered 0.
    #[test]
    fn a_changed_member_field_plans_a_replace_that_names_it() {
        use crate::cmd::reconcile::Action;
        let created = super::created_spec_of(&pod_doc(BASE));
        assert_eq!(
            planned(&pod_doc(BASE), Some(&created), &[]).action,
            Action::NoOp
        );
        for (spec, fields) in [
            (BASE.replace("900", "901"), vec!["containers.w.command"]),
            (BASE.replace("'1'", "'2'"), vec!["containers.w.env"]),
            (
                BASE.replace("env:", "resources: { limits: { memory: 64Mi } }, env:"),
                vec!["containers.w.resources"],
            ),
            (
                "{ volumes: [{ name: d, emptyDir: {} }], containers: [{ name: w, image: b, command: [sleep, '900'], env: [{ name: A, value: '1' }], volumeMounts: [{ name: d, mountPath: /d }] }] }"
                    .to_string(),
                vec!["containers.w.volumeMounts", "volumes"],
            ),
            (
                BASE.replace("{ containers", "{ hostname: h, containers"),
                vec!["hostname"],
            ),
            // Removed from the manifest: nothing takes it off the pod but a recreate.
            (
                "{ containers: [{ name: w, image: b, command: [sleep, '900'] }] }".to_string(),
                vec!["containers.w.env"],
            ),
        ] {
            let c = planned(&pod_doc(&spec), Some(&created), &[]);
            assert_eq!(c.action, Action::Replace, "{spec}");
            assert!(c.changed, "{spec}");
            assert_eq!(c.cold_fields, fields, "{spec}");
            assert_eq!(c.diffs.len(), fields.len(), "{spec}");
        }
    }

    /// The same declaration spelled another way, or a field that says nothing
    /// about a running pod, is not a change.
    #[test]
    fn a_pod_declared_the_same_is_not_replaced() {
        use crate::cmd::reconcile::Action;
        let created = super::created_spec_of(&pod_doc(BASE));
        for spec in [
            BASE.replace("name: w, image: b", "image: b, name: w"),
            BASE.replace("env:", "args: [], env:"),
            BASE.replace("{ containers", "{ volumes: [], containers"),
            BASE.replace("{ containers", "{ detach: false, containers"),
        ] {
            assert_eq!(
                planned(&pod_doc(&spec), Some(&created), &[]).action,
                Action::NoOp,
                "{spec}"
            );
        }
    }

    /// An upgrade must not ask to recreate the pods an older version created.
    #[test]
    fn a_pod_without_a_creation_record_is_named_not_replaced() {
        use crate::cmd::reconcile::Action;
        let c = planned(&pod_doc(BASE), None, &[]);
        assert_eq!(c.action, Action::NoOp);
        assert_eq!(c.conditions.len(), 1);
        assert_eq!(c.conditions[0].reason, "FieldsUnverifiable");
        assert!(c.conditions[0].message.contains("containers.w.env"));
    }

    #[test]
    fn an_ignored_member_field_plans_nothing() {
        use crate::cmd::reconcile::Action;
        let created = super::created_spec_of(&pod_doc(BASE));
        let changed = pod_doc(&BASE.replace("'1'", "'2'"));
        let c = planned(&changed, Some(&created), &["containers.w.env"]);
        assert_eq!(c.action, Action::NoOp);
    }

    /// The record sits in the member's annotations, which `inspect` prints.
    #[test]
    fn the_creation_record_holds_no_value() {
        let doc = pod_doc(&BASE.replace("'1'", "'hunter2-secret'"));
        let created = super::created_spec_of(&doc);
        assert!(created.contains_key("containers.w.env"));
        assert!(created.values().all(|v| v.starts_with("sha256:")));
        assert!(!format!("{created:?}").contains("hunter2"));
    }

    /// A key a later version adds to a nested block, null when nobody wrote it,
    /// leaves the digest alone.
    #[test]
    fn an_unwritten_nested_key_does_not_change_the_digest() {
        let digests = |s: &str| super::uncompared_digests(&serde_yaml::from_str(s).unwrap());
        assert_eq!(
            digests("{ volumes: [{ name: d, hostPath: { path: /x } }] }"),
            digests("{ volumes: [{ name: d, hostPath: { path: /x }, later: null, more: [] }] }")
        );
    }

    /// A member with no `name` is `c<i>` by position — the fallback
    /// `pod_member_run_opts` uses to build `<pod>-<member>`. Reproducing it here
    /// is what makes an unchanged pod diff to nothing; a different fallback
    /// would report drift forever.
    #[test]
    fn a_member_with_no_name_uses_the_same_fallback_by_position() {
        let doc: super::ManifestDoc = serde_yaml::from_str(
            "apiVersion: delonix.io/v1\nkind: Pod\nmetadata: { name: p }\nspec:\n  containers:\n    - image: nginx\n    - name: side\n      image: redis\n",
        )
        .unwrap();
        let d = super::desired(&doc).unwrap();
        assert_eq!(d.fields.get("containers").unwrap(), "c0=nginx,side=redis");
        for k in d.fields.keys() {
            assert!(
                super::RECONCILED_POD_FIELDS.contains(&k.as_str()),
                "{k} is compared but undocumented"
            );
        }
    }

    /// A pod member as the store holds one: the membership label, the declared
    /// position, and a `created_unix` shared with its peers — which is the whole
    /// point. Real members are created inside the same second, so the store's
    /// `Reverse(created_unix)` sort TIES on them and the tie-break decides.
    fn member(pod: &str, short: &str, idx: Option<u32>) -> Container {
        let mut c = Container::new(
            format!("id-{pod}-{short}"),
            format!("{pod}-{short}"),
            "alpine:3.19".to_string(),
            vec!["sleep".to_string(), "120".to_string()],
            "0".to_string(),
        );
        c.created_unix = 1_757_000_000;
        c.labels.insert(POD_LABEL.to_string(), pod.to_string());
        if let Some(i) = idx {
            c.labels.insert(POD_INDEX_LABEL.to_string(), i.to_string());
        }
        c
    }

    fn ordered(mut members: Vec<Container>) -> Vec<String> {
        members.sort_by_key(member_order);
        members.into_iter().map(|c| c.name).collect()
    }

    /// ACH-011. The manifest declares `web` then `side`; the store may hand them
    /// back either way round, because `Store::list` sorts by `created_unix` in
    /// SECONDS and two members of one pod tie there. Whatever order arrives, the
    /// declared one comes out — so `pod exec <pod> <cmd>` with no `--container`
    /// lands on `web` on every root, not on whichever file `read_dir` reached
    /// first.
    #[test]
    fn the_declared_order_survives_whatever_order_the_store_returns() {
        let declared = ["p-web", "p-side", "p-log"];
        let forwards = vec![
            member("p", "web", Some(0)),
            member("p", "side", Some(1)),
            member("p", "log", Some(2)),
        ];
        let backwards = vec![
            member("p", "log", Some(2)),
            member("p", "side", Some(1)),
            member("p", "web", Some(0)),
        ];
        // Alphabetical, which is what a name sort would have produced — and is
        // NOT the declared order. If this one passed by accident the assertion
        // would prove nothing.
        let alphabetical = vec![
            member("p", "log", Some(2)),
            member("p", "side", Some(1)),
            member("p", "web", Some(0)),
        ];
        for arrival in [forwards, backwards, alphabetical] {
            assert_eq!(ordered(arrival), declared);
        }
    }

    /// Pods created before the index label existed carry no index. Their declared
    /// order is gone and cannot be recovered, so the name decides: not the order
    /// they were written in, but the SAME answer on every root and every run.
    /// A wrong-but-stable default can be worked around; a coin flip cannot.
    #[test]
    fn a_pod_without_the_index_label_still_orders_the_same_way_every_time() {
        let expected = ["old-alpha", "old-beta", "old-zulu"];
        let one = vec![
            member("old", "zulu", None),
            member("old", "alpha", None),
            member("old", "beta", None),
        ];
        let other = vec![
            member("old", "beta", None),
            member("old", "zulu", None),
            member("old", "alpha", None),
        ];
        assert_eq!(ordered(one), expected);
        assert_eq!(ordered(other), expected);
    }

    /// A pod that was grown after the label landed: `pod create` stamps every
    /// member it creates, so a mixed pod only happens across an upgrade. The
    /// indexed members keep their declared order and the unlabelled ones sort
    /// after them by name — `u32::MAX` is the sentinel that puts them there.
    #[test]
    fn unlabelled_members_sort_after_the_declared_ones() {
        let mixed = vec![
            member("m", "extra", None),
            member("m", "second", Some(1)),
            member("m", "another", None),
            member("m", "first", Some(0)),
        ];
        assert_eq!(
            ordered(mixed),
            ["m-first", "m-second", "m-another", "m-extra"]
        );
    }

    /// `members_of` is what `resolve_target` reads, so the ordering has to hold
    /// through a real `Store` round-trip — the label survives serialization and
    /// the filter does not undo the sort.
    #[test]
    fn members_of_reads_the_declared_order_back_out_of_a_real_store() {
        let tmp = tempfile::tempdir().unwrap();
        let store = delonix_state::Store::open(tmp.path()).unwrap();
        // Saved back-to-front, and with a container that is not in the pod at
        // all, so the filter has something to drop.
        store.save(&member("p", "side", Some(1))).unwrap();
        store.save(&member("p", "web", Some(0))).unwrap();
        store.save(&member("other", "web", Some(0))).unwrap();
        let names: Vec<String> = members_of(&store, "p")
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, ["p-web", "p-side"]);
    }

    /// `semantics-pod-start-partial`: the head is up, the side member is
    /// stopped. `pod start` used to call `cmd_start` on the head first, get
    /// «already running» and stop there; the stopped member is the one that
    /// must be started, and the running one is left alone.
    #[test]
    fn pod_start_starts_the_stopped_members_and_leaves_the_running_ones() {
        let members = vec![member("p", "web", Some(0)), member("p", "side", Some(1))];
        let mut asked = Vec::new();
        let (started, running) = start_members(
            &members,
            |c| Ok(c.name == "p-web"),
            |c| {
                asked.push(c.name.clone());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(asked, ["p-side"]);
        assert_eq!(started, ["p-side"]);
        assert_eq!(running, ["p-web"]);
    }

    /// A pod already fully up is not an error, and nothing is started.
    #[test]
    fn pod_start_of_a_running_pod_starts_nothing_and_succeeds() {
        let members = vec![member("p", "web", Some(0)), member("p", "side", Some(1))];
        let (started, running) = start_members(
            &members,
            |_| Ok(true),
            |c| panic!("{} is running and must not be started", c.name),
        )
        .unwrap();
        assert!(started.is_empty());
        assert_eq!(running, ["p-web", "p-side"]);
    }

    /// A member that should start and does not still fails the command, with
    /// its own error, and the members after it are not reached.
    #[test]
    fn a_member_that_fails_to_start_still_fails_pod_start() {
        let members = vec![member("p", "web", Some(0)), member("p", "side", Some(1))];
        let mut asked = Vec::new();
        let e = start_members(
            &members,
            |_| Ok(false),
            |c| {
                asked.push(c.name.clone());
                Err(Error::NotFound(format!("image of {}", c.name)))
            },
        )
        .unwrap_err();
        assert_eq!(asked, ["p-web"]);
        assert_eq!(
            delonix_model::exitcode::for_error(&e),
            delonix_model::exitcode::for_error(&Error::NotFound(String::new()))
        );
        assert!(e.to_string().contains("p-web"), "{e}");
    }

    #[test]
    fn the_start_summary_names_what_was_left_running_and_never_counts_zero() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            start_summary("p", &s(&["p-web", "p-side"]), &[]),
            "pod/p: started 2 member(s)"
        );
        assert_eq!(
            start_summary("p", &s(&["p-side"]), &s(&["p-web"])),
            "pod/p: started 1 member(s); already running: p-web"
        );
        assert_eq!(
            start_summary("p", &[], &s(&["p-web", "p-side"])),
            "pod/p: already running: p-web, p-side"
        );
    }
}

#[cfg(test)]
mod member_label_tests {
    use super::*;

    fn members(spec: &str) -> Vec<delonix_compute::RunOpts> {
        let spec: PodSpec = serde_yaml::from_str(spec).expect("spec");
        container::pod_member_run_opts("web", None, spec, "pod-web").expect("members")
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const ONE: &str = "containers:\n  - name: app\n    image: nginx:alpine\n";

    /// The bug this slice closes. Measured before the fix, a member of this very
    /// pod carried `["delonix.io/pod=web", "delonix.io/pod-role=app.app",
    /// "delonix.io/pod-index=0"]` and nothing else, while `stack validate`
    /// answered `OK` to a Service selecting `app: web`.
    #[test]
    fn a_pods_own_labels_reach_every_member() {
        let mut m = members(ONE);
        stamp_member_labels("web", &mut m, "10.0.0.5", "appnet", &map(&[("app", "web")]));
        assert!(
            m[0].labels.contains(&"app=web".to_string()),
            "a Service selects on this label and it was not set: {:?}",
            m[0].labels
        );
    }

    /// Every member, not only the first: a Service's backend set is containers,
    /// so a two-container pod that labelled only one would resolve to half of
    /// itself.
    #[test]
    fn every_member_of_a_multi_container_pod_is_labelled() {
        let mut m = members(
            "containers:\n  - name: app\n    image: nginx:alpine\n  - name: side\n    image: busybox:latest\n",
        );
        assert_eq!(m.len(), 2);
        stamp_member_labels("web", &mut m, "10.0.0.5", "appnet", &map(&[("app", "web")]));
        for opts in &m {
            assert!(opts.labels.contains(&"app=web".to_string()));
        }
    }

    /// Several labels, and the engine's own still there: `matchLabels` is a
    /// logical AND, so a selector naming two keys needs both on the record, and
    /// `delonix.io/pod` is what still finds the members.
    #[test]
    fn the_engines_labels_survive_the_documents() {
        let mut m = members(ONE);
        stamp_member_labels(
            "web",
            &mut m,
            "10.0.0.5",
            "appnet",
            &map(&[("app", "web"), ("tier", "frontend")]),
        );
        let l = &m[0].labels;
        for want in [
            "app=web",
            "tier=frontend",
            &format!("{POD_LABEL}=web"),
            &format!("{POD_IP_LABEL}=10.0.0.5"),
            &format!("{POD_NETWORK_LABEL}=appnet"),
        ] {
            assert!(l.contains(&want.to_string()), "missing {want} in {l:?}");
        }
    }

    /// A document cannot shadow the pod's identity. `delonix.io/pod` is how
    /// `members_of` finds the containers of a pod: honouring a manifest that
    /// redefined it would hide the pod from `get pods` and from `rm`.
    #[test]
    fn a_reserved_label_is_dropped_not_honoured() {
        let mut m = members(ONE);
        stamp_member_labels(
            "web",
            &mut m,
            "10.0.0.5",
            "appnet",
            &map(&[(POD_LABEL, "somewhere-else"), ("app", "web")]),
        );
        let l = &m[0].labels;
        assert!(l.contains(&"app=web".to_string()));
        assert!(
            !l.contains(&format!("{POD_LABEL}=somewhere-else")),
            "the pod's identity was overwritten by the manifest: {l:?}"
        );
        // On the KEY and not on the prefix: `delonix.io/pod` is itself a prefix
        // of `delonix.io/pod-role` and `delonix.io/pod-index`, so counting
        // `starts_with(POD_LABEL)` counts five and proves nothing.
        let key = format!("{POD_LABEL}=");
        assert_eq!(
            l.iter().filter(|v| v.starts_with(&key)).count(),
            1,
            "exactly one pod label, the engine's: {l:?}"
        );
    }

    /// A pod with no labels gets no empty pair — `=` is not a label.
    #[test]
    fn no_labels_adds_nothing() {
        let mut m = members(ONE);
        let before = m[0].labels.len();
        stamp_member_labels("web", &mut m, "10.0.0.5", "appnet", &BTreeMap::new());
        assert_eq!(m[0].labels.len(), before + 2, "only the ip and the network");
    }

    /// An empty VALUE is a legal label and k8s uses it as a flag
    /// (`matchLabels: {canary: ""}`), so it is kept.
    #[test]
    fn an_empty_value_is_kept() {
        let pairs = user_label_pairs("web", &map(&[("canary", "")]));
        assert_eq!(pairs, vec!["canary=".to_string()]);
    }
}

#[cfg(test)]
mod service_alias_tests {
    use super::service_aliases;

    fn peer(service: &str, net: &str, ip: Option<&str>) -> (String, String, Option<String>) {
        (service.into(), net.into(), ip.map(str::to_string))
    }

    /// The peers `compose up` would put in a service's `/etc/hosts`: by service
    /// name, on the same network, the first instance of a replicated one, and
    /// only those that already have an address.
    #[test]
    fn a_lowered_pod_reaches_its_peers_by_service_name() {
        let got = service_aliases(
            "web",
            "shop_default",
            &[
                peer("db", "shop_default", Some("10.88.0.5/24")),
                peer("redis", "shop_default", Some("10.88.0.6")),
                peer("redis", "shop_default", Some("10.88.0.7")),
                peer("web", "shop_default", Some("10.88.0.8")),
                peer("queue", "shop_back", Some("10.89.0.2")),
                peer("worker", "shop_default", None),
            ],
        );
        let pairs: Vec<(String, Vec<String>)> =
            got.into_iter().map(|a| (a.ip, a.hostnames)).collect();
        assert_eq!(
            pairs,
            [
                ("10.88.0.5".to_string(), vec!["db".to_string()]),
                ("10.88.0.6".to_string(), vec!["redis".to_string()]),
            ]
        );
    }
}
