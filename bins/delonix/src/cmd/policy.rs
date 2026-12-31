//! Node-level runtime policy — a ceiling this host puts on what may run.
//!
//! # Why in the runtime and not only in an admission controller
//!
//! The same reasoning that put the capability ceiling in the CRI
//! (`DELONIX_CRI_CAP_CEILING`): everything reaching `cmd_run` has already been
//! authorised by whoever called it. A policy that lives only in a cluster's
//! admission chain runs in another process, on another machine, and this node
//! cannot see or verify its configuration.
//!
//! This is the local answer. It holds with Pod Security misconfigured, with a
//! `crictl` talking straight to the socket, and with somebody typing
//! `delonix container run --privileged` by hand.
//!
//! # Fail-closed, and loudly
//!
//! A policy that cannot be READ is not an absent policy — a truncated or
//! malformed file means somebody's intent is unknown, and running the workload
//! anyway is the silent degradation this engine refuses everywhere else.
//!
//! Absent, on the other hand, means absent: no file, no ceiling, byte-for-byte
//! the behaviour this engine has always had. Turning a missing file into a
//! default-deny would break every existing host on upgrade.
//!
//! # What moved, and what stayed
//!
//! The decision itself now lives in `delonix-security`, so the VM path
//! can reach the same gate the container path already did (ADR-0026). This file
//! is what is left over and cannot move: reading the file, rendering a refusal
//! in the operator's language, and recording the event.
//!
//! # `kind: RuntimePolicy` — the same ceiling, given a manifest form
//!
//! Until this, `policy.json` only ever existed as a file someone wrote by hand
//! or shipped with a golden image — no `stack apply` could raise or tighten it,
//! and a fleet of nodes had no declarative way to converge on one ceiling.
//!
//! **Reuses [`SecurityPolicy`] itself, not a parallel copy.** `RuntimePolicySpec`
//! below exists ONLY because `SecurityPolicy` cannot derive `schemars::JsonSchema`
//! — `delonix-security`'s `Cargo.toml` fixes its dependency count at
//! three, on purpose (ADR-0026: this crate decides on the highest-privilege path
//! of the runtime, and every dependency it grows is supply-chain surface there).
//! So the manifest-facing struct is a field-for-field mirror, and
//! [`to_security_policy`] turns one into the real, engine-side
//! [`SecurityPolicy`] by direct construction — no second validator, no
//! serialize-then-reparse. `enforce`/`admission::evaluate`/`.lint()` all run on
//! the SAME type regardless of whether it came from `policy.json` on disk or
//! from a manifest, so the two can never disagree about what a rule means.
//!
//! **Converges, but never tears down.** `stack apply` can raise or tighten the
//! ceiling like any other field-converging Kind (see `hot_fields` in
//! `delonix-stack::reconcile` — every field here is hot, since writing
//! `policy.json` needs no restart of anything). What it must NEVER do is lower
//! it: `stack destroy`/`apply --prune` simply not mentioning `kind:
//! RuntimePolicy` any more must not silently reopen the node. So `teardown:
//! false` in the Kind table, `ownable: false` here (there is nothing to carve
//! out per-stack — the file is a node-wide singleton, not owned content), and
//! the only way down is the imperative [`PolicyCmd::Unset`].
//!
//! **And lowering it is REFUSED, not merely undocumented.** Until 2026-12-08
//! this paragraph was the whole of the rule: `apply_one` overwrote
//! `policy.json` from the document without reading it, so an explicit
//! `denyPrivileged: false` over a stored `true` was applied with rc=0 and no
//! test pinned either reading. [`lowerings`] now compares the document against
//! the ceiling in force, field by field and in the direction each field points,
//! and [`refuse_lowering`] turns any step down into `DX-7803` before the file
//! is touched. Locked by `bins/delonix/tests/runtimepolicy_ceiling.rs` and by
//! `every_field_has_a_direction` below.

use delonix_model::{Error, Result};
use delonix_security as srt;
use srt::admission::{Decision, Violation, Workload};
use srt::policy::SecurityPolicy;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::kinds as k;
use super::manifest::{self, ManifestDoc};
use super::output::OutputFormat;
use clap::Subcommand;
use serde::{Deserialize, Serialize};

pub(crate) use srt::admission::{ContainerHardening, Request};

/// `<root>/policy.json`.
pub(crate) fn path(root: &Path) -> PathBuf {
    root.join("policy.json")
}

/// Reads the node policy. `Ok(None)` when there is none.
///
/// A file that exists and cannot be parsed is an ERROR, not a missing policy —
/// see the module doc.
pub(crate) fn load(root: &Path) -> Result<Option<SecurityPolicy>> {
    let p = path(root);
    let raw = match std::fs::read_to_string(&p) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::Invalid(super::po::tf(
                "runtime policy {path}: {err} — a policy that cannot be read is not an \
                 absent policy",
                &[("path", &p.display().to_string()), ("err", &e.to_string())],
            )))
        }
    };
    SecurityPolicy::parse(&raw).map(Some).map_err(|e| {
        Error::Invalid(super::po::tf(
            "runtime policy {path}: {err}",
            &[("path", &p.display().to_string()), ("err", &e.to_string())],
        ))
    })
}

/// One refusal, in the operator's language.
///
/// The first four `msgid`s are byte-identical to the ones that shipped in
/// v0.69.0 — changing the English would orphan the Portuguese catalog entry and
/// silently drop the translation.
fn render(v: &Violation) -> String {
    match v {
        Violation::Privileged => {
            super::po::t("--privileged is refused by this node's runtime policy").to_string()
        }
        Violation::HostNetwork => {
            super::po::t("--net host is refused by this node's runtime policy").to_string()
        }
        Violation::LatestTag { image } => super::po::tf(
            "image '{image}': this node's runtime policy refuses `:latest` and untagged \
             references — pin a version or a digest",
            &[("image", image)],
        ),
        Violation::Registry {
            image,
            host,
            allowed,
        } => super::po::tf(
            "image '{image}': registry '{host}' is not in this node's allowed list ({allowed})",
            &[
                ("image", image),
                ("host", host),
                ("allowed", &allowed.join(", ")),
            ],
        ),
        Violation::DevicePassthrough { devices } => super::po::tf(
            "device passthrough ({devices}) is refused by this node's runtime policy — it \
             hands the guest host hardware directly (a PCI device's DMA, or a host disk)",
            &[("devices", &devices.join(", "))],
        ),
        Violation::LatestVmImage { image } => super::po::tf(
            "VM image '{image}': this node's runtime policy refuses `:latest` and untagged \
             references — pin a version",
            &[("image", image)],
        ),
        Violation::ImageUrlHost { url, host, allowed } => super::po::tf(
            "boot image '{url}': host '{host}' is not in this node's allowed list ({allowed})",
            &[
                ("url", url),
                ("host", host),
                ("allowed", &allowed.join(", ")),
            ],
        ),
        Violation::LibvirtXmlOverlay => super::po::t(
            "raw libvirt domain XML (`--libvirt-xml`/`--libvirt-xml-overlay`) is refused by \
             this node's runtime policy — it is an unvalidated escape hatch around the typed \
             controls (denyLibvirtXmlOverlay)",
        )
        .to_string(),
        Violation::BaselineCapabilities { caps } => super::po::tf(
            "--cap-add {caps}: beyond the capabilities this node's runtime policy allows \
             (workloadSecurity: baseline)",
            &[("caps", &caps.join(", "))],
        ),
        Violation::BaselineHostNamespace { namespaces } => super::po::tf(
            "the host's {namespaces} namespace is refused by this node's runtime policy \
             (workloadSecurity: baseline)",
            &[("namespaces", &namespaces.join(", "))],
        ),
        Violation::BaselineUnconfined { profiles } => super::po::tf(
            "{profiles}=unconfined is refused by this node's runtime policy \
             (workloadSecurity: baseline)",
            &[("profiles", &profiles.join(", "))],
        ),
        Violation::BaselineHostPath { paths } => super::po::tf(
            "bind mount of the host path {paths} is refused by this node's runtime policy \
             (workloadSecurity: baseline) — use a named volume",
            &[("paths", &paths.join(", "))],
        ),
        Violation::BaselineUnmasked { paths } => super::po::tf(
            "a --masked-path/--readonly-path list that leaves {paths} unprotected is refused \
             by this node's runtime policy (workloadSecurity: baseline) — a custom list replaces \
             the default one, so include them",
            &[("paths", &paths.join(", "))],
        ),
        Violation::BaselineDevice { devices } => super::po::tf(
            "host device {devices} is refused by this node's runtime policy \
             (workloadSecurity: baseline)",
            &[("devices", &devices.join(", "))],
        ),
    }
}

/// Shows, at most once per process, the gaps the operator left open on the path
/// they are using.
///
/// Once per process is exactly once per command — this engine is daemonless, so
/// a CLI invocation is a process that is born, works and dies. Silenceable with
/// `DELONIX_POLICY_LINT=0` for anyone who has read it and decided otherwise.
fn show_lints(p: &SecurityPolicy, w: Workload) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SHOWN: AtomicBool = AtomicBool::new(false);

    if std::env::var("DELONIX_POLICY_LINT").as_deref() == Ok("0") {
        return;
    }
    if SHOWN.swap(true, Ordering::Relaxed) {
        return;
    }
    for l in p.lint().iter().filter(|l| l.applies_to(w)) {
        eprintln!(
            "{} [{}] {}",
            super::po::t("warning: runtime policy"),
            l.id,
            super::po::t(l.message)
        );
    }
}

/// Refuses the request when the node policy says so. No policy = no ceiling.
///
/// Under `mode: warn` the request proceeds and the reasons are printed — the
/// distinction between «refused» and «allowed, and here is what would have
/// refused it» is one an operator must never have to infer.
pub(crate) fn enforce(root: &Path, resource: &str, r: &Request<'_>) -> Result<()> {
    // The CLI loads with its OWN (translated) loader so a malformed policy's
    // refusal stays in the operator's language, and shows the lints the operator
    // left open on the path they are using. The admission EVENTS, though, are
    // emitted by `gate::decide` — the single point `delonix-node-api` and
    // `delonix-cri` share, so the CLI and the programmatic surfaces can never
    // disagree about what a given admission writes to the log.
    let policy = load(root)?;
    if let Some(p) = &policy {
        show_lints(p, r.workload);
    } else if std::env::var_os("DELONIX_REEXEC_ID").is_some() {
        // The second pass of `run --net <network>`: the first one recorded that
        // this node has no policy, and there is nothing to refuse.
        return Ok(());
    }
    let decision = srt::gate::decide(root, resource, policy.as_ref(), r);

    match decision {
        Decision::Allow => Ok(()),
        Decision::AllowWithWarnings(v) => {
            for line in v.iter().map(render) {
                eprintln!(
                    "{} {line}",
                    super::po::t("warning: runtime policy would refuse:")
                );
            }
            Ok(())
        }
        // A permission refusal, exit 77, like the source-override grants below:
        // the remedy is a permission (or a smaller request), never a retry.
        Decision::Deny(v) => Err(Error::coded(
            7802,
            Error::PermissionDenied(format!(
                "{}\n  {}",
                super::po::tf(
                    "refused by this node's runtime policy ({path}):",
                    &[("path", &path(root).display().to_string())],
                ),
                v.iter().map(render).collect::<Vec<_>>().join("\n  ")
            )),
        )),
    }
}

/// A canonical `a.b.c.d/len` (host bits clear), parsed. `None` for anything
/// else, including the bare address and the legacy two-octet form.
fn canonical_prefix(s: &str) -> Option<delonix_sdn::Cidr> {
    if !s.contains('/') || s.split('/').next()?.split('.').count() != 4 {
        return None;
    }
    let c = delonix_sdn::Cidr::parse(s)?;
    (format!("{}/{}", delonix_sdn::Cidr::fmt_u32(c.base), c.len) == s).then_some(c)
}

/// The anti-spoofing GRANTS a request asks for, checked against the node
/// policy (`allowedSourcePrefixes`, `allowSourceCheckOptOut`) before anything
/// is created.
///
/// The reverse of [`enforce`]: that one is a ceiling, where no policy means
/// nothing is refused; this is a permission, where no policy means nothing is
/// granted — the owner's rule that a tenant cannot switch the protection off on
/// their own. `mode: warn` does not change it: a grant is not a rule that can be
/// rolled out by «would have refused». Every refusal is written to the event log.
pub(crate) fn authorise_source_overrides(
    root: &Path,
    resource: &str,
    prefixes: &[String],
    opt_out: bool,
) -> Result<()> {
    authorise_grants(root, Grantee::Container, resource, prefixes, opt_out)
}

/// The same permission for a VM's tap (ADR-0121 D3): `--allow-mac-spoofing`
/// needs `allowSourceCheckOptOut`, and every `--allow-source` prefix must sit
/// inside one of `allowedSourcePrefixes`. Asked by `vm create` before anything
/// is built, on every backend — the libvirt nwfilter opt-out included, which
/// ADR-0055 always said the policy grants and nothing checked until this.
pub(crate) fn authorise_vm_source_overrides(
    root: &Path,
    resource: &str,
    prefixes: &[String],
    mac_opt_out: bool,
) -> Result<()> {
    authorise_grants(root, Grantee::Vm, resource, prefixes, mac_opt_out)
}

/// Who asked for a grant: it names the flag in the refusal and the event kind
/// in the log.
#[derive(Clone, Copy)]
enum Grantee {
    Container,
    Vm,
}

impl Grantee {
    fn kind(self) -> &'static str {
        match self {
            Grantee::Container => "container",
            Grantee::Vm => "vm",
        }
    }

    fn opt_out_refusal(self) -> String {
        match self {
            Grantee::Container => super::po::t(
                "--no-source-check: this node's policy does not grant it (allowSourceCheckOptOut)",
            )
            .to_string(),
            Grantee::Vm => super::po::t(
                "--allow-mac-spoofing: this node's policy does not grant it (allowSourceCheckOptOut)",
            )
            .to_string(),
        }
    }
}

fn authorise_grants(
    root: &Path,
    who: Grantee,
    resource: &str,
    prefixes: &[String],
    opt_out: bool,
) -> Result<()> {
    if prefixes.is_empty() && !opt_out {
        return Ok(());
    }
    let policy = load(root)?;
    let granted: Vec<delonix_sdn::Cidr> = policy
        .as_ref()
        .map(|p| {
            p.allowed_source_prefixes
                .iter()
                .filter_map(|g| canonical_prefix(g))
                .collect()
        })
        .unwrap_or_default();
    let mut refused = Vec::new();
    for p in prefixes {
        match canonical_prefix(p) {
            None => refused.push(super::po::tf(
                "--allow-source {prefix}: not a canonical a.b.c.d/len prefix",
                &[("prefix", p)],
            )),
            Some(c) if !granted.iter().any(|g| g.len <= c.len && g.contains(c.base)) => refused
                .push(super::po::tf(
                    "--allow-source {prefix}: not inside any prefix this node's policy grants \
                     (allowedSourcePrefixes)",
                    &[("prefix", p)],
                )),
            Some(_) => {}
        }
    }
    if opt_out
        && !policy
            .as_ref()
            .is_some_and(|p| p.allow_source_check_opt_out)
    {
        refused.push(who.opt_out_refusal());
    }
    if refused.is_empty() {
        return Ok(());
    }
    let detail = refused.join("; ");
    delonix_node::events::emit(
        root,
        who.kind(),
        "source-override-refused",
        "-",
        resource,
        Some(&detail),
    );
    Err(Error::coded(
        7801,
        Error::PermissionDenied(format!(
            "{}\n  {}",
            super::po::tf(
                "refused by this node's runtime policy ({path}):",
                &[("path", &path(root).display().to_string())],
            ),
            refused.join("\n  ")
        )),
    ))
}

/// The private-egress guard the node policy asks the network holder to
/// enforce. PURE.
///
/// A ceiling (`denyPrivateEgress`) with its grants (`allowedEgressPrefixes`):
/// no policy, or the field unset, is no guard at all — the behaviour of every
/// node before the field existed. `mode: warn` keeps the guard but counts
/// instead of dropping, which is what `warn` means for every other ceiling.
/// The grants only exist with the guard on; a grant with nothing to be an
/// exception to is reported by `lint`, not enforced.
pub(crate) fn private_egress_guard_of(
    p: Option<&SecurityPolicy>,
) -> delonix_sdn::infra::PrivateEgressGuard {
    use delonix_sdn::infra::{PrivateEgressGuard, PrivateEgressMode};
    match p {
        Some(p) if p.deny_private_egress => PrivateEgressGuard {
            mode: match p.mode {
                srt::policy::Mode::Enforce => PrivateEgressMode::Deny,
                srt::policy::Mode::Warn => PrivateEgressMode::Warn,
            },
            allowed: p.allowed_egress_prefixes.clone(),
        },
        _ => PrivateEgressGuard::default(),
    }
}

/// Hands the node policy's private-egress guard to the network holder, which
/// enforces it on every workload behind the node's uplink.
///
/// Called where the policy changes (`RuntimePolicy` apply, `policy unset`) and
/// before a container is started, so a `policy.json` edited by hand takes
/// effect at the next `container run` at the latest. Cheap when nothing
/// changed: an unchanged record is not rewritten, and a holder already
/// enforcing it is not touched. A policy that cannot be read is the same error
/// [`enforce`] gives — never an absent guard.
pub(crate) fn sync_private_egress(root: &Path) -> Result<()> {
    let policy = load(root)?;
    delonix_sdn::infra::set_private_egress_guard(&private_egress_guard_of(policy.as_ref()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// `kind: RuntimePolicy`
// ---------------------------------------------------------------------------

/// `spec` of `kind: RuntimePolicy` — a field-for-field mirror of
/// [`SecurityPolicy`]; see the module doc for why it is a separate type.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RuntimePolicySpec {
    /// `enforce` (refuse) or `warn` (allow and report). Omitted = `enforce`.
    //
    // Published as an `enum`, with `null` in the set: schemars emits
    // `"type": ["string", "null"]` for an `Option`, and a validator wants enum
    // and type to agree — without the `null` the schema would refuse the
    // explicitly-empty field the engine takes. The set is closed by
    // `to_security_policy`'s «mode '{value}' is neither 'enforce' nor 'warn'».
    #[serde(default)]
    #[schemars(extend("enum" = ["enforce", "warn", null]))]
    pub mode: Option<String>,
    /// Refuse `--privileged`.
    #[serde(default)]
    pub deny_privileged: bool,
    /// Refuse `--net host`, which shares the host's network namespace.
    #[serde(default)]
    pub deny_host_network: bool,
    /// Refuse a container image reference with no tag or with `:latest`.
    #[serde(default)]
    pub deny_latest_tag: bool,
    /// Only these registries may be pulled from. Empty = no opinion.
    #[serde(default)]
    pub allowed_registries: Vec<String>,
    /// `baseline`: refuse what `--privileged` is made of — capabilities beyond
    /// the Pod Security baseline set, the host's PID/IPC namespace,
    /// `seccomp`/`apparmor=unconfined`, host-path bind mounts, host devices
    /// and a custom masked/read-only path list that drops the defaults.
    /// Omitted = no opinion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_security: Option<WorkloadSecuritySpec>,
    /// Refuse `vm create --device` (VFIO PCI passthrough).
    #[serde(default)]
    pub deny_device_passthrough: bool,
    /// The PCI devices (BDFs) passthrough is allowed for WHILE
    /// `denyDevicePassthrough` is on — a GRANT, empty = no exception.
    #[serde(default)]
    pub allowed_passthrough_devices: Vec<String>,
    /// Refuse a VM disk image reference with no tag or with `:latest`.
    #[serde(default)]
    pub deny_latest_vm_image: bool,
    /// Hosts a `vm create --url-img` qcow2 may be fetched from. Empty = no opinion.
    #[serde(default)]
    pub allowed_image_url_hosts: Vec<String>,
    /// Refuse a VM created with raw libvirt domain XML (`--libvirt-xml`/
    /// `--libvirt-xml-overlay`, or a manifest's `libvirtXml`/`libvirtXmlOverlay`).
    #[serde(default)]
    pub deny_libvirt_xml_overlay: bool,
    /// Source prefixes a container or a VM may be authorised to use
    /// (`--allow-source`). A GRANT: empty = none.
    #[serde(default)]
    pub allowed_source_prefixes: Vec<String>,
    /// Lets a container switch the source check off (`--no-source-check`), and
    /// a VM leave the MAC pin (`--allow-mac-spoofing`). A GRANT: absent = refused.
    #[serde(default)]
    pub allow_source_check_opt_out: bool,
    /// Refuse new connections from a workload to private address space (10/8,
    /// 172.16/12, 192.168/16, 100.64/10): at the node's uplink for an engine
    /// network, in the container's own netns for its own uplink (the default
    /// `--net private`). Its own and routed networks are never matched;
    /// `--net host` is not covered.
    #[serde(default)]
    pub deny_private_egress: bool,
    /// Private destinations still reachable while `denyPrivateEgress` is on
    /// (canonical `a.b.c.d/len`). A GRANT: empty = none.
    #[serde(default)]
    pub allowed_egress_prefixes: Vec<String>,
}

/// The profiles `workloadSecurity` accepts — an enum in the published schema,
/// so an editor using it refuses `restricted` as it is typed. `stack
/// plan`/`apply` refuse it before any effect. `manifest validate` does NOT:
/// it does not deserialise a RuntimePolicy's values into their types
/// (`denyPrivateEgress: maybe` passes it too), which is older than this field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadSecuritySpec {
    /// The Kubernetes Pod Security Standards baseline profile.
    Baseline,
}

/// Names accepted in the `spec` of `kind: RuntimePolicy` (unknown-field warning,
/// schema) — and also what the reconciler compares, since every field here
/// converges live (rewriting `policy.json` needs no restart of anything).
pub const RUNTIME_POLICY_SPEC_FIELDS: &[&str] = &[
    "mode",
    "denyPrivileged",
    "denyHostNetwork",
    "denyLatestTag",
    "allowedRegistries",
    "workloadSecurity",
    "denyDevicePassthrough",
    "allowedPassthroughDevices",
    "denyLatestVmImage",
    "allowedImageUrlHosts",
    "denyLibvirtXmlOverlay",
    "allowedSourcePrefixes",
    "allowSourceCheckOptOut",
    "denyPrivateEgress",
    "allowedEgressPrefixes",
];
pub const RECONCILED_RUNTIME_POLICY_FIELDS: &[&str] = RUNTIME_POLICY_SPEC_FIELDS;

/// Turns the manifest-facing mirror into the real, engine-side
/// [`SecurityPolicy`] — direct field construction, not a second validator.
/// The spec check the apply runs, for `stack validate` (ADR-0069).
///
/// Measured on `54f78a81c`: `mode: naoexiste` answered `stack validate: OK`,
/// rc 0, while `stack plan` refused it with «mode 'naoexiste' is neither
/// 'enforce' nor 'warn'».
pub(crate) fn spec_problem(doc: &crate::cmd::manifest::ManifestDoc) -> Option<String> {
    let spec: RuntimePolicySpec = match crate::cmd::manifest::spec_of(doc) {
        Ok(s) => s,
        Err(e) => return Some(e.to_string()),
    };
    to_security_policy(&spec).err().map(|e| e.to_string())
}

pub(crate) fn to_security_policy(spec: &RuntimePolicySpec) -> Result<SecurityPolicy> {
    let mode = match spec.mode.as_deref() {
        None | Some("enforce") => srt::policy::Mode::Enforce,
        Some("warn") => srt::policy::Mode::Warn,
        Some(other) => {
            return Err(Error::Invalid(super::po::tf(
                "RuntimePolicy: mode '{value}' is neither 'enforce' nor 'warn'",
                &[("value", other)],
            )))
        }
    };
    let workload_security = spec.workload_security.map(|w| match w {
        WorkloadSecuritySpec::Baseline => srt::policy::WorkloadSecurity::Baseline,
    });
    Ok(SecurityPolicy {
        mode,
        workload_security,
        deny_privileged: spec.deny_privileged,
        deny_host_network: spec.deny_host_network,
        deny_latest_tag: spec.deny_latest_tag,
        allowed_registries: spec.allowed_registries.clone(),
        deny_device_passthrough: spec.deny_device_passthrough,
        allowed_passthrough_devices: spec.allowed_passthrough_devices.clone(),
        deny_latest_vm_image: spec.deny_latest_vm_image,
        allowed_image_url_hosts: spec.allowed_image_url_hosts.clone(),
        deny_libvirt_xml_overlay: spec.deny_libvirt_xml_overlay,
        allowed_source_prefixes: spec.allowed_source_prefixes.clone(),
        allow_source_check_opt_out: spec.allow_source_check_opt_out,
        deny_private_egress: spec.deny_private_egress,
        allowed_egress_prefixes: spec.allowed_egress_prefixes.clone(),
    })
}

/// The profile name as the manifest spells it, `-` for none.
fn workload_security_label(w: Option<srt::policy::WorkloadSecurity>) -> &'static str {
    match w {
        Some(srt::policy::WorkloadSecurity::Baseline) => "baseline",
        None => "-",
    }
}

fn mode_label(m: srt::policy::Mode) -> &'static str {
    match m {
        srt::policy::Mode::Enforce => "enforce",
        srt::policy::Mode::Warn => "warn",
    }
}

/// A boolean field rendered the way this table reads best: what the policy
/// DENIES, not a bare `true`/`false` a reader has to map back onto the name.
fn deny_flag(b: bool) -> &'static str {
    if b {
        "deny"
    } else {
        "-"
    }
}

/// A GRANT rendered as what it allows — the reverse of [`deny_flag`].
fn grant_flag(b: bool) -> &'static str {
    if b {
        "allow"
    } else {
        "-"
    }
}

fn sorted_joined(v: &[String]) -> String {
    let mut v = v.to_vec();
    v.sort();
    v.join(",")
}

/// Manifest-named field → normalized value, read by BOTH `desired` and
/// `actual` so the diff never compares apples to oranges. `mode`/booleans/lists
/// are all rendered the same way regardless of which side produced them.
fn fields_of(p: &SecurityPolicy) -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    f.insert("mode".into(), mode_label(p.mode).into());
    f.insert("denyPrivileged".into(), p.deny_privileged.to_string());
    f.insert("denyHostNetwork".into(), p.deny_host_network.to_string());
    f.insert("denyLatestTag".into(), p.deny_latest_tag.to_string());
    f.insert(
        "allowedRegistries".into(),
        sorted_joined(&p.allowed_registries),
    );
    f.insert(
        "workloadSecurity".into(),
        workload_security_label(p.workload_security).into(),
    );
    f.insert(
        "denyDevicePassthrough".into(),
        p.deny_device_passthrough.to_string(),
    );
    f.insert(
        "allowedPassthroughDevices".into(),
        sorted_joined(&p.allowed_passthrough_devices),
    );
    f.insert(
        "denyLatestVmImage".into(),
        p.deny_latest_vm_image.to_string(),
    );
    f.insert(
        "allowedImageUrlHosts".into(),
        sorted_joined(&p.allowed_image_url_hosts),
    );
    f.insert(
        "denyLibvirtXmlOverlay".into(),
        p.deny_libvirt_xml_overlay.to_string(),
    );
    f.insert(
        "allowedSourcePrefixes".into(),
        sorted_joined(&p.allowed_source_prefixes),
    );
    f.insert(
        "allowSourceCheckOptOut".into(),
        p.allow_source_check_opt_out.to_string(),
    );
    f.insert(
        "denyPrivateEgress".into(),
        p.deny_private_egress.to_string(),
    );
    f.insert(
        "allowedEgressPrefixes".into(),
        sorted_joined(&p.allowed_egress_prefixes),
    );
    f
}

/// One field left MORE permissive than it is now, named for the refusal.
/// `None` when the document raises the field, tightens it, or leaves it alone.
fn deny_dropped(name: &str, held: bool, asked: bool) -> Option<String> {
    (held && !asked).then(|| format!("{name}: deny -> -"))
}

/// A GRANT switched on — the opposite direction to [`deny_dropped`], because a
/// grant is an exception TO a ceiling rather than part of it.
fn grant_opened(name: &str, held: bool, asked: bool) -> Option<String> {
    (!held && asked).then(|| format!("{name}: - -> allow"))
}

/// A GRANT list handing out an exception it does not hand out now. Dropping
/// entries is a tightening; empty is no exception at all.
fn grants_added(name: &str, held: &[String], asked: &[String]) -> Option<String> {
    let added: Vec<&str> = asked
        .iter()
        .map(String::as_str)
        .filter(|a| !held.iter().any(|h| h == a))
        .collect();
    (!added.is_empty()).then(|| format!("{name}: + {}", added.join(",")))
}

/// An allowlist where EMPTY means "no opinion", and is therefore the most
/// permissive state of all — the reverse of a grant list, and the reason this
/// cannot be one comparison for every list-shaped field.
///
/// Two ways down: emptying the list and lifting the restriction altogether, or
/// naming something a NON-empty list did not name. Emptying is reported as its
/// own line, because "+ nothing" would read as no change at all.
///
/// The first branch is the one a grant list does not have, and the one this
/// function got wrong first: from an EMPTY list, every destination is already
/// allowed, so naming some of them is a tightening and not a widening. Reading
/// it as "+ ghcr.io" refused the very move an operator makes to start
/// restricting a node — caught by `tightening_and_no_change_are_not_lowerings`.
fn allowlist_widened(name: &str, held: &[String], asked: &[String]) -> Option<String> {
    if held.is_empty() {
        return None;
    }
    if asked.is_empty() {
        return Some(format!(
            "{name}: [{}] -> [] (restriction lifted)",
            sorted_joined(held)
        ));
    }
    grants_added(name, held, asked)
}

/// Every way `asked` would LOWER the ceiling `held` already sets, one line per
/// field. Empty means it raises it, tightens it, or leaves it exactly where it
/// is. PURE — it reads nothing and writes nothing.
///
/// # Why this exists
///
/// `stack apply` converges this Kind like any other and may raise or tighten
/// the ceiling. What it may NEVER do is lower it (owner decision, 2026-12-08):
/// the node's ceiling is the one thing that must not be weakened by the same
/// declarative path that a stack's own manifest controls, or a host is reopened
/// by an edit that reads like any other field change. The way down is the
/// imperative [`PolicyCmd::Unset`], which asks for confirmation and prints what
/// it removed.
///
/// Before this check the module doc said so and nothing enforced it: an
/// explicit `denyPrivileged: false` over a stored `true` was applied with rc=0,
/// and no test pinned either reading.
///
/// # Why it destructures both sides
///
/// Taken apart WITHOUT `..` on purpose: a sixteenth field added to
/// [`SecurityPolicy`] stops this file compiling until somebody says which way it
/// points. A field nobody classified would otherwise pass through here in
/// silence, and a ceiling that silently lets one rule through is worse than no
/// check — it reads as enforced. `every_field_has_a_direction` pins the other
/// half: that each field is not merely mentioned but actually reported when it
/// goes the wrong way.
fn lowerings(held: &SecurityPolicy, asked: &SecurityPolicy) -> Vec<String> {
    let SecurityPolicy {
        mode: held_mode,
        deny_privileged: held_deny_privileged,
        deny_host_network: held_deny_host_network,
        deny_latest_tag: held_deny_latest_tag,
        allowed_registries: held_allowed_registries,
        workload_security: held_workload_security,
        deny_device_passthrough: held_deny_device_passthrough,
        allowed_passthrough_devices: held_allowed_passthrough_devices,
        deny_latest_vm_image: held_deny_latest_vm_image,
        allowed_image_url_hosts: held_allowed_image_url_hosts,
        deny_libvirt_xml_overlay: held_deny_libvirt_xml_overlay,
        allowed_source_prefixes: held_allowed_source_prefixes,
        allow_source_check_opt_out: held_allow_source_check_opt_out,
        deny_private_egress: held_deny_private_egress,
        allowed_egress_prefixes: held_allowed_egress_prefixes,
    } = held;
    let SecurityPolicy {
        mode: asked_mode,
        deny_privileged: asked_deny_privileged,
        deny_host_network: asked_deny_host_network,
        deny_latest_tag: asked_deny_latest_tag,
        allowed_registries: asked_allowed_registries,
        workload_security: asked_workload_security,
        deny_device_passthrough: asked_deny_device_passthrough,
        allowed_passthrough_devices: asked_allowed_passthrough_devices,
        deny_latest_vm_image: asked_deny_latest_vm_image,
        allowed_image_url_hosts: asked_allowed_image_url_hosts,
        deny_libvirt_xml_overlay: asked_deny_libvirt_xml_overlay,
        allowed_source_prefixes: asked_allowed_source_prefixes,
        allow_source_check_opt_out: asked_allow_source_check_opt_out,
        deny_private_egress: asked_deny_private_egress,
        allowed_egress_prefixes: asked_allowed_egress_prefixes,
    } = asked;

    [
        // `warn` keeps every rule and stops refusing anything: the ceiling is
        // still described and no longer held, which is exactly a lowering.
        (matches!(held_mode, srt::policy::Mode::Enforce)
            && matches!(asked_mode, srt::policy::Mode::Warn))
        .then(|| "mode: enforce -> warn".to_string()),
        deny_dropped(
            "denyPrivileged",
            *held_deny_privileged,
            *asked_deny_privileged,
        ),
        deny_dropped(
            "denyHostNetwork",
            *held_deny_host_network,
            *asked_deny_host_network,
        ),
        deny_dropped(
            "denyLatestTag",
            *held_deny_latest_tag,
            *asked_deny_latest_tag,
        ),
        allowlist_widened(
            "allowedRegistries",
            held_allowed_registries,
            asked_allowed_registries,
        ),
        // One profile is all there is, so losing it loses the whole baseline
        // check rather than relaxing it by a step.
        (held_workload_security.is_some() && asked_workload_security.is_none()).then(|| {
            format!(
                "workloadSecurity: {} -> -",
                workload_security_label(*held_workload_security)
            )
        }),
        deny_dropped(
            "denyDevicePassthrough",
            *held_deny_device_passthrough,
            *asked_deny_device_passthrough,
        ),
        grants_added(
            "allowedPassthroughDevices",
            held_allowed_passthrough_devices,
            asked_allowed_passthrough_devices,
        ),
        deny_dropped(
            "denyLatestVmImage",
            *held_deny_latest_vm_image,
            *asked_deny_latest_vm_image,
        ),
        allowlist_widened(
            "allowedImageUrlHosts",
            held_allowed_image_url_hosts,
            asked_allowed_image_url_hosts,
        ),
        deny_dropped(
            "denyLibvirtXmlOverlay",
            *held_deny_libvirt_xml_overlay,
            *asked_deny_libvirt_xml_overlay,
        ),
        grants_added(
            "allowedSourcePrefixes",
            held_allowed_source_prefixes,
            asked_allowed_source_prefixes,
        ),
        grant_opened(
            "allowSourceCheckOptOut",
            *held_allow_source_check_opt_out,
            *asked_allow_source_check_opt_out,
        ),
        deny_dropped(
            "denyPrivateEgress",
            *held_deny_private_egress,
            *asked_deny_private_egress,
        ),
        grants_added(
            "allowedEgressPrefixes",
            held_allowed_egress_prefixes,
            asked_allowed_egress_prefixes,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The refusal's error, with NO side effect of any kind.
///
/// Split from [`refuse_lowering`] because `stack plan` asks the same question
/// and a plan must not write: emitting the event here would put a refusal in
/// the node's event log for a command that changed nothing and was never asked
/// to. The apply emits it; the plan only reads.
///
/// Exit 77 beside the other two runtime-policy refusals (`DX-7801`, `DX-7802`),
/// because what the declarative path is missing is a permission — not an
/// argument to fix, and never something to retry.
fn lowering_error(root: &Path, name: &str, down: &[String]) -> Error {
    Error::coded(
        7803,
        Error::PermissionDenied(format!(
            "{}\n  {}\n{}",
            super::po::tf(
                "RuntimePolicy/{name}: this would lower the ceiling this node already holds ({path}) — nothing was written:",
                &[("name", name), ("path", &path(root).display().to_string())],
            ),
            down.join("\n  "),
            super::po::t(
                "An apply may only raise or tighten the ceiling. The way down is `delonix policy unset`."
            ),
        )),
    )
}

/// The apply's refusal: the same error, plus the event. A ceiling that refuses
/// something leaves a record of it, for the same reason
/// `source-override-refused` does.
fn refuse_lowering(root: &Path, name: &str, down: &[String]) -> Error {
    delonix_node::events::emit(
        root,
        "runtimepolicy",
        "policy-lowering-refused",
        "-",
        name,
        Some(&down.join("; ")),
    );
    lowering_error(root, name, down)
}

/// The refusal `stack plan` shows for ONE document, or `None` when the document
/// raises the ceiling, tightens it, or leaves it alone.
///
/// Mirrors `node::topology_refusal` (ADR-0117): a refusal that can only be
/// discovered by reading real state becomes a per-resource `Action::Conflict`
/// with the rule's OWN error, so the row keeps `DX-7803` and the remedy this
/// module wrote. Without it the plan said «1 field to update» and the apply then
/// refused — and `stack plan --detailed-exitcode`, a drift gate, answered 2
/// («there are changes») for a plan no apply would ever carry out.
///
/// Reads nothing but `policy.json` and writes nothing at all.
pub(crate) fn ceiling_refusal(doc: &ManifestDoc) -> Option<Error> {
    let root = super::util::state_root();
    let (name, down) = lowering_of(&root, doc)?;
    Some(lowering_error(&root, &name, &down))
}

/// What a document would lower, and the name to report it under. Shared by the
/// plan and the apply gate so the two can never answer differently; the EVENT is
/// not here, because only one of the two callers may write one.
fn lowering_of(root: &Path, doc: &ManifestDoc) -> Option<(String, Vec<String>)> {
    let held = load(root).ok()??;
    let spec: RuntimePolicySpec = manifest::spec_of(doc).ok()?;
    let asked = to_security_policy(&spec).ok()?;
    let down = lowerings(&held, &asked);
    (!down.is_empty()).then(|| (doc.metadata.name.clone(), down))
}

/// The first ceiling refusal among `docs`, for the apply gate.
///
/// The first ceiling refusal among `docs`, QUIET — for `stack plan`, whose
/// `--detailed-exitcode` has to answer with this rule's own number instead of
/// the generic `DX-5601` «belongs to another stack», which is false here and
/// names no way out.
pub(crate) fn ceiling_refusal_of(docs: &[ManifestDoc]) -> Option<Error> {
    let root = super::util::state_root();
    let (name, down) = first_lowering(&root, docs)?;
    Some(lowering_error(&root, &name, &down))
}

/// The same refusal for the APPLY gate, which EMITS THE EVENT.
///
/// The gate refuses before `apply_one` is ever reached, so without this the
/// apply's refusal went silent the moment the gate was added — a ceiling that
/// refuses something has to leave a record, and the record used to come from
/// `apply_one`. Exactly one event either way: through the gate it is emitted
/// here and `apply_one` is never called; by any other path `apply_one` still
/// emits its own.
///
/// Measured at the APPLY and not read back from the plan, the same reason
/// `node::topology_refusal_of` gives: the ceiling on disk can change between a
/// `stack plan` and the `stack apply` that follows it, and a stale answer would
/// be stale in the one direction that matters — permitting a write the ceiling
/// now forbids.
pub(crate) fn ceiling_refusal_recorded(docs: &[ManifestDoc]) -> Option<Error> {
    let root = super::util::state_root();
    let (name, down) = first_lowering(&root, docs)?;
    Some(refuse_lowering(&root, &name, &down))
}

fn first_lowering(root: &Path, docs: &[ManifestDoc]) -> Option<(String, Vec<String>)> {
    manifest::of_kind(docs, k::RUNTIME_POLICY)
        .into_iter()
        .find_map(|doc| lowering_of(root, doc))
}

/// Writes the policy to `<root>/policy.json` atomically — the same file
/// [`load`]/[`enforce`] read, so a `stack apply` takes effect on the very next
/// `container run`/`vm create`, including ones later in the SAME apply (this
/// Kind's layer runs first — see `run_layers` in `cmd/stack.rs`).
fn write(root: &Path, p: &SecurityPolicy) -> Result<()> {
    let bytes =
        serde_json::to_vec_pretty(p).map_err(|e| Error::Invalid(format!("runtime policy: {e}")))?;
    delonix_state::write_atomic(&path(root), &bytes)
        .map_err(|e| Error::Invalid(format!("runtime policy: {e}")))
}

fn apply_one(doc: &ManifestDoc) -> Result<()> {
    let root = super::util::state_root();
    let spec: RuntimePolicySpec = manifest::spec_of(doc)?;
    let policy = to_security_policy(&spec)?;
    // The ceiling already in force, READ BEFORE anything is written — the one
    // question a converging Kind on this file has to ask, and the one this
    // function did not ask until now. See [`lowerings`] for the decision.
    //
    // Absent means absent: with no `policy.json` there is no ceiling to lower,
    // so the first apply of this Kind on a fresh node writes whatever it says.
    // A file that exists and cannot be READ now refuses the apply, where before
    // it was overwritten without being looked at — somebody's intent is
    // unknown, and this module's own header calls overwriting it the silent
    // degradation the engine refuses everywhere else.
    if let Some(held) = load(&root)? {
        let down = lowerings(&held, &policy);
        if !down.is_empty() {
            return Err(refuse_lowering(&root, &doc.metadata.name, &down));
        }
    }
    write(&root, &policy)?;
    // The private-egress guard is enforced by the network holder, not at
    // admission: hand it the new policy now, so the running node changes
    // with the file instead of at the next workload start.
    sync_private_egress(&root)?;
    println!(
        "{}",
        super::po::tf(
            "RuntimePolicy/{name}: node security policy updated ({path})",
            &[
                ("name", &doc.metadata.name),
                ("path", &path(&root).display().to_string()),
            ],
        )
    );
    Ok(())
}

pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    for doc in manifest::of_kind(docs, k::RUNTIME_POLICY) {
        apply_one(doc)?;
    }
    Ok(())
}

/// `stack apply`'s live-update path for an `Action::Update` — applying a
/// `RuntimePolicy` document already fully overwrites `policy.json`, the same
/// shape `FirewallPolicy`/`IPPool`/`Service` use: a separate per-field path
/// would be a second way to write the same file.
pub(crate) fn converge_doc(doc: &ManifestDoc) -> Result<()> {
    apply_one(doc)
}

/// What the manifest declares, for the reconciler.
pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: RuntimePolicySpec = manifest::spec_of(doc)?;
    let policy = to_security_policy(&spec)?;
    Ok(super::reconcile::Desired {
        kind: k::RUNTIME_POLICY.into(),
        name: doc.metadata.name.clone(),
        fields: fields_of(&policy),
        converges: true,
        // No record of its own to carve out per stack — `policy.json` is a
        // node-wide singleton, not content a stack owns. See the module doc
        // and `no_teardown_reason` (`cmd/stack.rs`).
        ownable: false,
    })
}

/// What is actually on the machine, for the reconciler. Absent (no
/// `policy.json`) means no [`super::reconcile::Actual`] entry at all — that is
/// what makes the very first `stack apply` of a `RuntimePolicy` document plan
/// as `Create` rather than `Update`.
pub(crate) fn actual(docs: &[ManifestDoc]) -> Result<Vec<super::reconcile::Actual>> {
    let root = super::util::state_root();
    let mut out = Vec::new();
    for doc in manifest::of_kind(docs, k::RUNTIME_POLICY) {
        let Some(current) = load(&root)? else {
            continue;
        };
        out.push(super::reconcile::Actual {
            kind: k::RUNTIME_POLICY.into(),
            name: doc.metadata.name.clone(),
            fields: fields_of(&current),
            owner: None,
            last_applied: None,
            protect: false,
        });
    }
    Ok(out)
}

/// `(present, status)` for `stack ls`/`describe`/`wait` — a singleton, so
/// there is nothing to key on besides the file itself existing.
pub(crate) fn presence_of() -> (String, String) {
    let root = super::util::state_root();
    match load(&root) {
        Ok(Some(p)) => (
            "yes".into(),
            super::po::tf("mode={mode}", &[("mode", mode_label(p.mode))]),
        ),
        Ok(None) => ("no".into(), "-".into()),
        Err(e) => ("?".into(), e.to_string()),
    }
}

/// Dry-run: the spec with defaults materialized (`stack apply --dry-run`).
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: RuntimePolicySpec = manifest::spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

#[derive(Serialize)]
struct LsRow {
    mode: String,
    #[serde(rename = "denyPrivileged")]
    deny_privileged: bool,
    #[serde(rename = "denyHostNetwork")]
    deny_host_network: bool,
    #[serde(rename = "denyLatestTag")]
    deny_latest_tag: bool,
    #[serde(rename = "allowedRegistries")]
    allowed_registries: Vec<String>,
    #[serde(rename = "workloadSecurity", skip_serializing_if = "Option::is_none")]
    workload_security: Option<&'static str>,
    #[serde(rename = "denyDevicePassthrough")]
    deny_device_passthrough: bool,
    #[serde(rename = "allowedPassthroughDevices")]
    allowed_passthrough_devices: Vec<String>,
    #[serde(rename = "denyLatestVmImage")]
    deny_latest_vm_image: bool,
    #[serde(rename = "allowedImageUrlHosts")]
    allowed_image_url_hosts: Vec<String>,
    #[serde(rename = "denyLibvirtXmlOverlay")]
    deny_libvirt_xml_overlay: bool,
    #[serde(rename = "allowedSourcePrefixes")]
    allowed_source_prefixes: Vec<String>,
    #[serde(rename = "allowSourceCheckOptOut")]
    allow_source_check_opt_out: bool,
    #[serde(rename = "denyPrivateEgress")]
    deny_private_egress: bool,
    #[serde(rename = "allowedEgressPrefixes")]
    allowed_egress_prefixes: Vec<String>,
    path: String,
}

fn ls_row(root: &Path, p: &SecurityPolicy) -> LsRow {
    LsRow {
        mode: mode_label(p.mode).to_string(),
        deny_privileged: p.deny_privileged,
        deny_host_network: p.deny_host_network,
        deny_latest_tag: p.deny_latest_tag,
        allowed_registries: p.allowed_registries.clone(),
        workload_security: p
            .workload_security
            .map(|w| workload_security_label(Some(w))),
        deny_device_passthrough: p.deny_device_passthrough,
        allowed_passthrough_devices: p.allowed_passthrough_devices.clone(),
        deny_latest_vm_image: p.deny_latest_vm_image,
        allowed_image_url_hosts: p.allowed_image_url_hosts.clone(),
        deny_libvirt_xml_overlay: p.deny_libvirt_xml_overlay,
        allowed_source_prefixes: p.allowed_source_prefixes.clone(),
        allow_source_check_opt_out: p.allow_source_check_opt_out,
        deny_private_egress: p.deny_private_egress,
        allowed_egress_prefixes: p.allowed_egress_prefixes.clone(),
        path: path(root).display().to_string(),
    }
}

/// `delonix get runtimepolicies`.
pub(crate) fn cmd_ls(format: OutputFormat) -> Result<()> {
    let root = super::util::state_root();
    let format = super::config::resolve_output(&root, format);
    let current = load(&root)?;
    if format == OutputFormat::Json {
        let rows: Vec<LsRow> = current.iter().map(|p| ls_row(&root, p)).collect();
        return super::output::print_json(&rows);
    }
    let mut t = super::output::Table::new(&[
        "MODE",
        "PRIVILEGED",
        "HOST-NET",
        "LATEST-TAG",
        "REGISTRIES",
        "WORKLOAD-SEC",
        "PASSTHROUGH",
        "PASSTHROUGH-OK",
        "LATEST-VM",
        "URL-HOSTS",
        "LIBVIRT-XML",
        "SRC-PREFIXES",
        "SRC-CHECK-OFF",
        "PRIVATE-EGRESS",
        "EGRESS-GRANTS",
    ]);
    if let Some(p) = &current {
        t.row(vec![
            mode_label(p.mode).to_string(),
            deny_flag(p.deny_privileged).to_string(),
            deny_flag(p.deny_host_network).to_string(),
            deny_flag(p.deny_latest_tag).to_string(),
            list_or_dash(&p.allowed_registries),
            workload_security_label(p.workload_security).to_string(),
            deny_flag(p.deny_device_passthrough).to_string(),
            list_or_dash(&p.allowed_passthrough_devices),
            deny_flag(p.deny_latest_vm_image).to_string(),
            list_or_dash(&p.allowed_image_url_hosts),
            deny_flag(p.deny_libvirt_xml_overlay).to_string(),
            list_or_dash(&p.allowed_source_prefixes),
            grant_flag(p.allow_source_check_opt_out).to_string(),
            deny_flag(p.deny_private_egress).to_string(),
            list_or_dash(&p.allowed_egress_prefixes),
        ]);
    }
    t.print();
    if current.is_none() {
        println!(
            "{}",
            super::po::t("no runtime policy is set — this node refuses nothing by policy")
        );
    }
    Ok(())
}

fn list_or_dash(v: &[String]) -> String {
    if v.is_empty() {
        "-".into()
    } else {
        v.join(",")
    }
}

/// `delonix describe runtimepolicy <name>`. A singleton addressed through a
/// manifest name that does not change what is shown — every name describes
/// the same `policy.json`, printed once per name given (same contract every
/// other `describe` gives: one block per name on the command line).
pub(crate) fn cmd_describe(names: &[String]) -> Result<()> {
    let root = super::util::state_root();
    let Some(p) = load(&root)? else {
        // Like every other `describe` of what is not there (#1795).
        return Err(Error::NotFound(format!(
            "runtimepolicy: {} (this node has no policy)",
            names.join(", ")
        )));
    };
    for name in names {
        let mut d = super::output::Describe::new();
        d.field("Name", name);
        d.field("File", path(&root).display().to_string());
        d.field("Present", super::po::t("yes"));
        d.field("Mode", mode_label(p.mode));
        // Short keys, deliberately: `Describe::field` pads to a fixed
        // column (see `KEY_W`), and a key at or past that width glues
        // straight onto its value with no gap — `deny_flag` already
        // says "deny"/"-", so dropping the "Deny " prefix here loses
        // nothing.
        d.field("Privileged", deny_flag(p.deny_privileged));
        d.field("Host network", deny_flag(p.deny_host_network));
        d.field("Latest tag", deny_flag(p.deny_latest_tag));
        d.list("Registries", &p.allowed_registries);
        d.field("Workload sec", workload_security_label(p.workload_security));
        d.field("Passthrough", deny_flag(p.deny_device_passthrough));
        d.list("Passthrough OK", &p.allowed_passthrough_devices);
        d.field("Latest VM tag", deny_flag(p.deny_latest_vm_image));
        d.list("URL hosts", &p.allowed_image_url_hosts);
        d.field("Libvirt XML", deny_flag(p.deny_libvirt_xml_overlay));
        d.list("Src prefixes", &p.allowed_source_prefixes);
        d.field("Src check off", grant_flag(p.allow_source_check_opt_out));
        d.field("Private egress", deny_flag(p.deny_private_egress));
        d.list("Egress grants", &p.allowed_egress_prefixes);
        d.print();
        println!();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `delonix policy unset` — the only way the ceiling comes down
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum PolicyCmd {
    /// Remove the node's security ceiling (`<root>/policy.json`).
    ///
    /// The ONLY way it comes down: `stack apply --prune`/`stack destroy` never
    /// touch it, even when the manifest stops declaring `kind: RuntimePolicy` —
    /// see the module doc. Asks for confirmation on a terminal; `--force` for
    /// scripts.
    Unset {
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short = 'f', long)]
        force: bool,
    },
}

pub fn run(cmd: PolicyCmd) -> Result<()> {
    match cmd {
        PolicyCmd::Unset { force } => cmd_unset(force),
    }
}

/// The settings a policy carries, as one line — shared by the confirmation
/// preview and the final "removed" message, so `--force` (which skips the
/// interactive preview entirely, same as every other `prune::confirm` caller
/// in this CLI) still leaves a printed record of what was there before it was
/// deleted. Deleting a security ceiling is never allowed to be silent about
/// what it was.
fn summarize(p: &SecurityPolicy) -> String {
    super::po::tf(
        "mode={mode} denyPrivileged={priv} denyHostNetwork={net} denyLatestTag={tag} \
         allowedRegistries=[{regs}] workloadSecurity={wsec} denyDevicePassthrough={pass} \
         allowedPassthroughDevices=[{passok}] denyLatestVmImage={vmtag} \
         allowedImageUrlHosts=[{hosts}] denyLibvirtXmlOverlay={lvxml} \
         allowedSourcePrefixes=[{srcp}] \
         allowSourceCheckOptOut={srcoff} denyPrivateEgress={privegress} \
         allowedEgressPrefixes=[{egressp}]",
        &[
            ("mode", mode_label(p.mode)),
            ("priv", &p.deny_privileged.to_string()),
            ("net", &p.deny_host_network.to_string()),
            ("tag", &p.deny_latest_tag.to_string()),
            ("regs", &p.allowed_registries.join(", ")),
            ("wsec", workload_security_label(p.workload_security)),
            ("pass", &p.deny_device_passthrough.to_string()),
            ("passok", &p.allowed_passthrough_devices.join(", ")),
            ("vmtag", &p.deny_latest_vm_image.to_string()),
            ("hosts", &p.allowed_image_url_hosts.join(", ")),
            ("lvxml", &p.deny_libvirt_xml_overlay.to_string()),
            ("srcp", &p.allowed_source_prefixes.join(", ")),
            ("srcoff", &p.allow_source_check_opt_out.to_string()),
            ("privegress", &p.deny_private_egress.to_string()),
            ("egressp", &p.allowed_egress_prefixes.join(", ")),
        ],
    )
}

fn cmd_unset(force: bool) -> Result<()> {
    let root = super::util::state_root();
    let p = path(&root);
    let Some(current) = load(&root)? else {
        println!(
            "{}",
            super::po::t("no runtime policy is set — nothing to remove")
        );
        return Ok(());
    };
    let summary = summarize(&current);
    let preview = super::po::tf(
        "about to remove {path} — {summary}",
        &[("path", &p.display().to_string()), ("summary", &summary)],
    );
    if !super::prune::confirm(
        force,
        super::po::t(
            "`policy unset` removes the node's security ceiling — pass --force to confirm \
             when not on a terminal",
        ),
        Some(preview),
        super::po::t(
            "This removes every rule the node currently enforces at admission. Continue? [y/N]",
        ),
    )? {
        return Ok(());
    }
    std::fs::remove_file(&p).map_err(|e| {
        Error::Invalid(super::po::tf(
            "could not remove {path}: {err}",
            &[("path", &p.display().to_string()), ("err", &e.to_string())],
        ))
    })?;
    // No policy, no private-egress guard: the holder stops refusing too.
    sync_private_egress(&root)?;
    // Printed even under `--force`, which skips the interactive preview
    // above: the ONE thing that must never be true of removing a security
    // ceiling is that nobody can see afterwards what it used to refuse.
    println!(
        "{}",
        super::po::tf(
            "{path}: removed ({summary}) — this node no longer refuses anything by policy",
            &[("path", &p.display().to_string()), ("summary", &summary)],
        )
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tightest ceiling every field can express, and the loosest. Lists are
    /// deliberately asymmetric: for a GRANT list (`allowedPassthroughDevices`
    /// and friends) empty is the tightest, while for a restriction allowlist
    /// (`allowedRegistries`, `allowedImageUrlHosts`) empty means "no opinion"
    /// and is the LOOSEST state there is.
    fn tightest() -> SecurityPolicy {
        SecurityPolicy {
            mode: srt::policy::Mode::Enforce,
            deny_privileged: true,
            deny_host_network: true,
            deny_latest_tag: true,
            allowed_registries: vec!["ghcr.io".into()],
            workload_security: Some(srt::policy::WorkloadSecurity::Baseline),
            deny_device_passthrough: true,
            allowed_passthrough_devices: vec![],
            deny_latest_vm_image: true,
            allowed_image_url_hosts: vec!["images.example.org".into()],
            deny_libvirt_xml_overlay: true,
            allowed_source_prefixes: vec![],
            allow_source_check_opt_out: false,
            deny_private_egress: true,
            allowed_egress_prefixes: vec![],
        }
    }

    fn loosest() -> SecurityPolicy {
        SecurityPolicy {
            mode: srt::policy::Mode::Warn,
            deny_privileged: false,
            deny_host_network: false,
            deny_latest_tag: false,
            allowed_registries: vec![],
            workload_security: None,
            deny_device_passthrough: false,
            allowed_passthrough_devices: vec!["0000:3b:00.0".into()],
            deny_latest_vm_image: false,
            allowed_image_url_hosts: vec![],
            deny_libvirt_xml_overlay: false,
            allowed_source_prefixes: vec!["10.0.0.0/8".into()],
            allow_source_check_opt_out: true,
            deny_private_egress: false,
            allowed_egress_prefixes: vec!["192.168.0.0/16".into()],
        }
    }

    /// EVERY field of the spec must be reported when it goes the wrong way.
    ///
    /// The destructuring in [`lowerings`] makes a new field a compile error;
    /// this makes a new field that is destructured and then not *compared* a
    /// test failure. Both halves are needed: a ceiling that silently lets one
    /// rule through is worse than no ceiling, because it reads as enforced.
    #[test]
    fn every_field_has_a_direction() {
        let down = lowerings(&tightest(), &loosest());
        let named: std::collections::BTreeSet<&str> = down
            .iter()
            .map(|l| l.split(':').next().unwrap_or(""))
            .collect();
        let expected: std::collections::BTreeSet<&str> =
            RUNTIME_POLICY_SPEC_FIELDS.iter().copied().collect();
        assert_eq!(
            named,
            expected,
            "fields not reported when loosened: {:?}",
            expected.difference(&named).collect::<Vec<_>>()
        );
    }

    /// The other direction is not a refusal: tightening every field at once,
    /// and the identity, both pass. Without this the check could refuse
    /// everything and still pass the test above.
    #[test]
    fn tightening_and_no_change_are_not_lowerings() {
        assert!(
            lowerings(&loosest(), &tightest()).is_empty(),
            "tightening every field was read as a lowering"
        );
        assert!(lowerings(&tightest(), &tightest()).is_empty());
        assert!(lowerings(&loosest(), &loosest()).is_empty());
    }

    /// A restriction allowlist is not a grant list, and this is the asymmetry
    /// that makes one comparison for both impossible.
    #[test]
    fn an_emptied_allowlist_is_a_lowering_but_an_emptied_grant_list_is_not() {
        let mut held = tightest();
        held.allowed_passthrough_devices = vec!["0000:3b:00.0".into()];
        let mut asked = held.clone();
        asked.allowed_passthrough_devices = vec![];
        assert!(
            lowerings(&held, &asked).is_empty(),
            "taking a grant away was read as a lowering"
        );

        let mut asked = held.clone();
        asked.allowed_registries = vec![];
        let down = lowerings(&held, &asked);
        assert_eq!(down.len(), 1, "{down:?}");
        assert!(
            down[0].starts_with("allowedRegistries:"),
            "the line must name the field that moved: {:?}",
            down[0]
        );
        assert!(
            down[0].contains("restriction lifted"),
            "emptying an allowlist must not read as '+ nothing': {:?}",
            down[0]
        );

        // And the direction this got wrong first: from an EMPTY allowlist every
        // registry is already allowed, so naming some of them is a TIGHTENING.
        // Reading it as "+ ghcr.io" refused the very move an operator makes to
        // start restricting a node.
        let mut held = tightest();
        held.allowed_registries = vec![];
        let mut asked = held.clone();
        asked.allowed_registries = vec!["ghcr.io".into()];
        assert!(
            lowerings(&held, &asked).is_empty(),
            "starting to restrict registries was read as a lowering"
        );
    }

    /// A file that exists and does not parse is an ERROR. Treating it as «no
    /// policy» would let a typo silently disable the node's ceiling.
    #[test]
    fn an_unparseable_policy_is_an_error_not_an_absent_one() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(path(d), "{ not json").unwrap();
        assert!(load(d).is_err());
        // An unknown field is refused too — `denyPriviledged` spelled wrong
        // would otherwise read as "allowed".
        std::fs::write(path(d), r#"{"denyPriviledged": true}"#).unwrap();
        assert!(load(d).is_err(), "a typo must not read as permissive");
    }

    #[test]
    fn no_file_means_no_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        assert_eq!(load(d).unwrap(), None);
        assert!(enforce(d, "web", &Request::container("alpine:latest", true, true)).is_ok());
    }

    /// `rule` doubles as `Event::action` in the engine log (see
    /// `SecurityEvent::emit`); count a specific gap-#5 rule on `root`.
    fn unconstrained_events(root: &Path, rule: &str) -> usize {
        delonix_node::events::read(root)
            .iter()
            .filter(|e| e.kind == "security" && e.action == rule)
            .count()
    }

    /// Gap #5: a node with no `RuntimePolicy` at all refuses nothing — that
    /// is unchanged — but until now it also recorded nothing. Now every
    /// `enforce` on such a node leaves a line a caller can count.
    #[test]
    fn no_policy_at_all_is_recorded_as_unconstrained() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        enforce(d, "web", &Request::container("alpine:latest", true, true)).unwrap();
        assert_eq!(
            unconstrained_events(d, srt::event::unconstrained::NO_RUNTIME_POLICY),
            1
        );
        assert_eq!(
            unconstrained_events(d, srt::event::unconstrained::WORKLOAD_POLICY_SILENT),
            0,
            "no policy at all is NO_RUNTIME_POLICY, not WORKLOAD_POLICY_SILENT"
        );
    }

    /// A `RuntimePolicy` is configured, but every field that applies is on
    /// the CONTAINER path — a VM request still finds nothing that could have
    /// refused it, which is the asymmetry `SecurityPolicy::lint` already
    /// warns about, now also a fact in the event log.
    #[test]
    fn a_policy_silent_for_this_workloads_path_is_recorded_too() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(path(d), r#"{"denyPrivileged": true}"#).unwrap();
        let devices = vec!["0000:01:00.0".to_string()];
        enforce(d, "db-01", &Request::virtual_machine(None, &devices, None)).unwrap();
        assert_eq!(
            unconstrained_events(d, srt::event::unconstrained::WORKLOAD_POLICY_SILENT),
            1
        );
        assert_eq!(
            unconstrained_events(d, srt::event::unconstrained::NO_RUNTIME_POLICY),
            0,
            "a policy DOES exist here — this is the other half of the gap"
        );
    }

    /// A policy that constrains the workload's own path records neither
    /// unconstrained rule, even when the request is clean and `evaluate`
    /// itself produces no event (`Decision::Allow`).
    #[test]
    fn a_policy_that_constrains_this_workload_records_nothing_unconstrained() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(d.join("policy.json"), r#"{"denyPrivileged": true}"#).unwrap();
        enforce(d, "web", &Request::container("alpine:3.20", false, false)).unwrap();
        assert_eq!(
            unconstrained_events(d, srt::event::unconstrained::NO_RUNTIME_POLICY),
            0
        );
        assert_eq!(
            unconstrained_events(d, srt::event::unconstrained::WORKLOAD_POLICY_SILENT),
            0
        );
    }

    /// The gap this crate was written to close, end to end through the file.
    #[test]
    fn a_vm_with_passthrough_is_refused_by_the_file_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(path(d), r#"{"denyDevicePassthrough": true}"#).unwrap();
        let devices = vec!["0000:01:00.0".to_string()];
        let e = enforce(d, "db-01", &Request::virtual_machine(None, &devices, None)).unwrap_err();
        assert!(format!("{e}").contains("0000:01:00.0"), "{e}");
    }

    /// V3 end to end through the file: with a per-device allowlist, the listed
    /// BDF is admitted and any other is refused by name.
    #[test]
    fn the_passthrough_allowlist_is_honoured_through_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(
            path(d),
            r#"{"denyDevicePassthrough": true, "allowedPassthroughDevices": ["0000:65:00.1"]}"#,
        )
        .unwrap();
        let ok = vec!["0000:65:00.1".to_string()];
        assert!(enforce(d, "db-01", &Request::virtual_machine(None, &ok, None)).is_ok());
        let bad = vec!["0000:02:00.0".to_string()];
        let e = enforce(d, "db-01", &Request::virtual_machine(None, &bad, None)).unwrap_err();
        assert!(format!("{e}").contains("0000:02:00.0"), "{e}");
    }

    /// V5 end to end through the file: a request carrying raw libvirt XML is
    /// refused when the node denies the escape hatch, and admitted otherwise.
    #[test]
    fn deny_libvirt_xml_overlay_is_honoured_through_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(path(d), r#"{"denyLibvirtXmlOverlay": true}"#).unwrap();
        let plain = Request::virtual_machine(Some("golden:1.0"), &[], None);
        assert!(enforce(d, "db-01", &plain).is_ok());
        let raw =
            Request::virtual_machine(Some("golden:1.0"), &[], None).with_libvirt_xml_overlay(true);
        let e = enforce(d, "db-01", &raw).unwrap_err();
        assert!(format!("{e}").contains("libvirt"), "{e}");
    }

    /// A refusal at admission is a PERMISSION refusal: DX-7802, exit 77 — the
    /// same class as the source-override grants (DX-7801), never the exit 1 of a
    /// malformed request.
    #[test]
    fn an_admission_refusal_exits_77_with_its_own_number() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(path(d), r#"{"denyPrivileged": true}"#).unwrap();
        let e = enforce(d, "web", &Request::container("alpine:3.20", true, false)).unwrap_err();
        assert_eq!(e.number(), 7802, "{e}");
        assert_eq!(delonix_model::exitcode::for_error(&e), 77, "{e}");
    }

    /// Every refusal is rendered — a violation with no message would reach the
    /// operator as a blank line.
    #[test]
    fn every_violation_renders_to_something() {
        let all = [
            Violation::Privileged,
            Violation::HostNetwork,
            Violation::LatestTag { image: "a".into() },
            Violation::Registry {
                image: "a".into(),
                host: "h".into(),
                allowed: vec!["g".into()],
            },
            Violation::DevicePassthrough {
                devices: vec!["0000:01:00.0".into()],
            },
            Violation::LatestVmImage { image: "a".into() },
            Violation::ImageUrlHost {
                url: "https://x/y".into(),
                host: "x".into(),
                allowed: vec!["z".into()],
            },
            Violation::LibvirtXmlOverlay,
        ];
        for v in &all {
            assert!(!render(v).trim().is_empty(), "{v:?} rendered empty");
        }
    }

    fn doc(spec_yaml: &str) -> ManifestDoc {
        ManifestDoc {
            api_version: "security.delonix.io/v1alpha1".into(),
            kind: k::RUNTIME_POLICY.into(),
            metadata: manifest::Metadata {
                name: "node-ceiling".into(),
                namespace: None,
                labels: Default::default(),
                annotations: Default::default(),
            },
            spec: serde_yaml::from_str(spec_yaml).unwrap(),
        }
    }

    /// The full end-to-end shape: a manifest doc becomes a real
    /// [`SecurityPolicy`] with every field carried across, byte for byte.
    #[test]
    fn a_manifest_doc_becomes_the_real_security_policy() {
        let d = doc(r#"
            mode: warn
            denyPrivileged: true
            denyHostNetwork: true
            denyLatestTag: true
            allowedRegistries: [ghcr.io, docker.io]
            denyDevicePassthrough: true
            denyLatestVmImage: true
            allowedImageUrlHosts: [cloud.debian.org]
            "#);
        let policy =
            to_security_policy(&manifest::spec_of::<RuntimePolicySpec>(&d).unwrap()).unwrap();
        assert_eq!(policy.mode, srt::policy::Mode::Warn);
        assert!(policy.deny_privileged);
        assert!(policy.deny_host_network);
        assert!(policy.deny_latest_tag);
        assert_eq!(policy.allowed_registries, ["ghcr.io", "docker.io"]);
        assert!(policy.deny_device_passthrough);
        assert!(policy.deny_latest_vm_image);
        assert_eq!(policy.allowed_image_url_hosts, ["cloud.debian.org"]);
    }

    /// Omitted `mode` means `enforce` — the same default `SecurityPolicy`
    /// itself has, never re-decided here.
    #[test]
    fn an_empty_spec_means_enforce_and_no_opinion() {
        let d = doc("{}");
        let policy =
            to_security_policy(&manifest::spec_of::<RuntimePolicySpec>(&d).unwrap()).unwrap();
        assert_eq!(policy, SecurityPolicy::default());
    }

    /// An unrecognised `mode` is refused with the value named — never silently
    /// coerced into `enforce`, which would read as "the strictest setting
    /// applied" when the truth is a typo went unnoticed.
    #[test]
    fn an_unknown_mode_is_refused_by_name() {
        let d = doc("mode: sometimes");
        let spec: RuntimePolicySpec = manifest::spec_of(&d).unwrap();
        let e = to_security_policy(&spec).unwrap_err();
        assert!(format!("{e}").contains("sometimes"), "{e}");
    }

    #[test]
    fn workload_security_converts_and_an_unknown_profile_is_refused_by_name() {
        let d = doc("workloadSecurity: baseline");
        let p = to_security_policy(&manifest::spec_of(&d).unwrap()).unwrap();
        assert_eq!(
            p.workload_security,
            Some(srt::policy::WorkloadSecurity::Baseline)
        );
        let d = doc("workloadSecurity: restricted");
        let e = manifest::spec_of::<RuntimePolicySpec>(&d).unwrap_err();
        assert!(format!("{e}").contains("restricted"), "{e}");
    }

    /// `policy.json` is a singleton with no teardown, so EVERY compared field
    /// must converge in place: a cold one plans a `Replace` nothing can carry
    /// out. Four were missing until this test (`denyPrivateEgress` among
    /// them), and turning the egress guard on in an applied manifest was
    /// refused.
    #[test]
    fn every_compared_runtime_policy_field_is_hot() {
        let hot = delonix_stack::reconcile::hot_fields_for(k::RUNTIME_POLICY);
        let mut compared = RECONCILED_RUNTIME_POLICY_FIELDS.to_vec();
        let mut hot = hot.to_vec();
        compared.sort_unstable();
        hot.sort_unstable();
        assert_eq!(compared, hot);
    }

    /// `desired`/`actual` build the field map from the SAME function
    /// (`fields_of`), so a manifest applied once and read back produces zero
    /// diff — the round-trip `stack plan` depends on.
    #[test]
    fn desired_and_actual_agree_on_an_unchanged_policy() {
        let d = doc("denyPrivileged: true\nallowedRegistries: [ghcr.io, docker.io]");
        let spec: RuntimePolicySpec = manifest::spec_of(&d).unwrap();
        let policy = to_security_policy(&spec).unwrap();
        let want = super::desired(&d).unwrap();
        let have = fields_of(&policy);
        assert_eq!(want.fields, have);
        assert!(want.converges);
        assert!(
            !want.ownable,
            "a node-wide ceiling is not per-stack content"
        );
    }

    /// A field left out of `RUNTIME_POLICY_SPEC_FIELDS` would warn on every
    /// manifest that writes the whole spec — this is the drift-guard the other
    /// Kinds' `*_SPEC_FIELDS` tests already run.
    #[test]
    fn every_field_serde_writes_is_in_the_accept_list() {
        let spec = RuntimePolicySpec {
            mode: Some("warn".into()),
            deny_privileged: true,
            deny_host_network: true,
            deny_latest_tag: true,
            allowed_registries: vec!["ghcr.io".into()],
            workload_security: Some(WorkloadSecuritySpec::Baseline),
            deny_device_passthrough: true,
            allowed_passthrough_devices: vec!["0000:65:00.1".into()],
            deny_latest_vm_image: true,
            allowed_image_url_hosts: vec!["x".into()],
            deny_libvirt_xml_overlay: true,
            allowed_source_prefixes: vec!["10.99.0.0/16".into()],
            allow_source_check_opt_out: true,
            deny_private_egress: true,
            allowed_egress_prefixes: vec!["192.168.50.10/32".into()],
        };
        let v = serde_yaml::to_value(&spec).unwrap();
        let serde_yaml::Value::Mapping(m) = v else {
            panic!("not a mapping")
        };
        for key in m.keys().filter_map(|k| k.as_str()) {
            assert!(
                RUNTIME_POLICY_SPEC_FIELDS.contains(&key),
                "'{key}' is written by Serialize and missing from the accept list"
            );
        }
    }
    // ---- the private-egress guard the policy hands to the network holder ----

    #[test]
    fn no_policy_and_an_unset_field_mean_no_guard() {
        use delonix_sdn::infra::PrivateEgressGuard;
        assert_eq!(private_egress_guard_of(None), PrivateEgressGuard::default());
        let p = SecurityPolicy::parse(r#"{"denyPrivileged": true}"#).unwrap();
        assert_eq!(
            private_egress_guard_of(Some(&p)),
            PrivateEgressGuard::default()
        );
        // A grant alone opens nothing and closes nothing: there is no guard.
        let p = SecurityPolicy::parse(r#"{"allowedEgressPrefixes": ["10.9.0.0/16"]}"#).unwrap();
        assert_eq!(
            private_egress_guard_of(Some(&p)),
            PrivateEgressGuard::default()
        );
    }

    #[test]
    fn the_policy_guard_denies_and_carries_its_grants() {
        use delonix_sdn::infra::PrivateEgressMode;
        let p = SecurityPolicy::parse(
            r#"{"denyPrivateEgress": true, "allowedEgressPrefixes": ["192.168.50.10/32"]}"#,
        )
        .unwrap();
        let g = private_egress_guard_of(Some(&p));
        assert_eq!(g.mode, PrivateEgressMode::Deny);
        assert_eq!(g.allowed, ["192.168.50.10/32"]);
        // And the holder gets a script that drops the private ranges.
        let script = delonix_sdn::infra::private_egress_guard_script(&g).unwrap();
        assert!(script.contains("192.168.0.0/16"), "{script}");
        assert!(script.contains("counter drop"), "{script}");
    }

    #[test]
    fn warn_mode_counts_instead_of_dropping() {
        use delonix_sdn::infra::PrivateEgressMode;
        let p = SecurityPolicy::parse(r#"{"mode": "warn", "denyPrivateEgress": true}"#).unwrap();
        assert_eq!(
            private_egress_guard_of(Some(&p)).mode,
            PrivateEgressMode::Warn
        );
    }

    #[test]
    fn a_manifest_doc_carries_the_private_egress_fields() {
        let d = doc(r#"
            denyPrivateEgress: true
            allowedEgressPrefixes: [192.168.50.10/32]
            "#);
        let policy =
            to_security_policy(&manifest::spec_of::<RuntimePolicySpec>(&d).unwrap()).unwrap();
        assert!(policy.deny_private_egress);
        assert_eq!(policy.allowed_egress_prefixes, ["192.168.50.10/32"]);
        let f = fields_of(&policy);
        assert_eq!(f["denyPrivateEgress"], "true");
        assert_eq!(f["allowedEgressPrefixes"], "192.168.50.10/32");
    }

    /// The events a grant check wrote, as `kind/action`.
    fn grant_events(root: &Path) -> Vec<String> {
        delonix_node::events::read(root)
            .iter()
            .filter(|e| e.action.starts_with("source-") || e.action.starts_with("mac-"))
            .map(|e| format!("{}/{}", e.kind, e.action))
            .collect()
    }

    /// ADR-0121 D3, and ADR-0055's own sentence: the node policy grants a VM's
    /// anti-spoofing opt-out, never the request. No policy grants nothing, and
    /// the refusal is logged as a VM's, not a container's.
    #[test]
    fn a_vms_mac_opt_out_needs_the_node_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        // Nothing asked: nothing to grant, whatever the policy.
        assert!(authorise_vm_source_overrides(d, "pve1", &[], false).is_ok());
        // No policy at all: refused, DX-7801, and the refusal is a VM event.
        let e = authorise_vm_source_overrides(d, "pve1", &[], true).unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("--allow-mac-spoofing"), "{msg}");
        assert!(msg.contains("allowSourceCheckOptOut"), "{msg}");
        assert!(!msg.contains("--no-source-check"), "{msg}");
        assert_eq!(e.number(), 7801, "{msg}");
        assert_eq!(grant_events(d), ["vm/source-override-refused"]);
        // The grant: accepted.
        std::fs::write(path(d), r#"{"allowSourceCheckOptOut": true}"#).unwrap();
        assert!(authorise_vm_source_overrides(d, "pve1", &[], true).is_ok());
    }

    #[test]
    fn a_vms_source_prefixes_must_sit_inside_a_granted_one() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let ask = |p: &str| vec![p.to_string()];
        assert!(authorise_vm_source_overrides(d, "pve1", &ask("10.10.0.0/16"), false).is_err());
        std::fs::write(path(d), r#"{"allowedSourcePrefixes": ["10.10.0.0/16"]}"#).unwrap();
        // Inside the grant, the grant itself included.
        assert!(authorise_vm_source_overrides(d, "pve1", &ask("10.10.0.0/16"), false).is_ok());
        assert!(authorise_vm_source_overrides(d, "pve1", &ask("10.10.7.0/24"), false).is_ok());
        // Outside it, wider than it, or not canonical: refused, naming the flag.
        for p in ["10.11.0.0/16", "10.0.0.0/8", "10.10.0.1/16"] {
            let e = authorise_vm_source_overrides(d, "pve1", &ask(p), false).unwrap_err();
            let msg = format!("{e:#}");
            assert!(msg.contains(&format!("--allow-source {p}")), "{p}: {msg}");
        }
        // The MAC opt-out is a separate grant: prefixes do not imply it.
        assert!(authorise_vm_source_overrides(d, "pve1", &ask("10.10.0.0/16"), true).is_err());
    }

    /// The container's check is the same gate with its own flag names and its
    /// own event kind — unchanged by the VM one.
    #[test]
    fn the_containers_opt_out_keeps_its_own_flag_and_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let e = authorise_source_overrides(d, "web", &[], true).unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("--no-source-check"), "{msg}");
        assert!(!msg.contains("--allow-mac-spoofing"), "{msg}");
        assert_eq!(grant_events(d), ["container/source-override-refused"]);
    }
}
