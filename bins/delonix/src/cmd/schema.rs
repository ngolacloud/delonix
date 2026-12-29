//! `delonix schema` / `delonix explain` — the manifest schema, **generated from
//! the code** (ADR-0007).
//!
//! Until this existed, the schema lived in two independent places: the Rust
//! structs, which are the truth, and `docs/kinds.html`, written by hand. This
//! repo has already paid for that shape three times (the v0.32.2 sweep found the
//! docs calling `serve docker-api` read-only, `cluster kubeadm` HA-less, and
//! `network` overlay-less — each written correctly once and then quietly become
//! a lie). Generation is the fix; another review pass buys one more correct
//! snapshot, not a property.
//!
//! Two surfaces, one source:
//!
//! - **`delonix schema`** emits JSON Schema. Point an editor at it with one
//!   comment at the top of the manifest and you get completion, type checking
//!   and the field docs inline while you type:
//!   ```yaml
//!   # yaml-language-server: $schema=./delonix.schema.json
//!   ```
//! - **`delonix explain <kind>[.path]`** answers the same question in the
//!   terminal, the way `kubectl explain` does.
//!
//! **The doc-comments on the spec structs are now user-facing.** A note written
//! for a maintainer shows up in somebody's editor. That is a gain, but it is a
//! change in what those comments are for, and it is said out loud here rather
//! than discovered.

use clap::Subcommand;
use delonix_model::{Error, Result};
use schemars::generate::SchemaSettings;
use schemars::SchemaGenerator;

use super::kinds as k;
use super::{provision, storage, volume};

/// The Kinds that have a TYPED spec, and therefore a real schema.
///
/// A Kind missing from this list is reported as «no typed schema» rather than
/// omitted — a schema that silently covers half the manifest would validate a
/// typo into looking correct, which is worse than not validating at all.
/// `Storage` is the one Kind deliberately NOT here, and not for lack of
/// attention. It has no spec type of its own: `kind: Storage` is rewritten into
/// `kind: Volume` with an `nfs:`/`cifs:`/`webdav:` block (`lower_storage`),
/// reading the raw `Value`. Typing it would mean authoring a struct that exists
/// only to be described — a second, hand-maintained copy of fields the
/// `NetShareSpec` already owns, which is the exact arrangement ADR-0007 exists
/// to abolish. So it stays untyped and [`no_typed_schema`] names the spelling to
/// use instead.
const TYPED_KINDS: &[&str] = &[
    k::RUNTIME_POLICY,
    k::CONTAINER,
    k::POD,
    k::APPLICATION,
    k::JOB,
    k::VOLUME,
    k::OBJECT_STORAGE,
    k::NETWORK,
    k::VM,
    k::SECRET,
    k::CONFIG,
    k::IMAGE,
    k::APP,
    k::GATEWAY,
    k::DEPENDENCY,
    k::NETWORK_ROUTE,
    k::HTTP_ROUTE,
    k::INGRESS,
    k::FIREWALL_POLICY,
    k::NETWORK_ACCESS_RULE,
    k::NETWORK_GATEWAY,
    k::NETWORK_ZONE,
    k::SYSTEM_CONTAINER,
    k::SERVICE,
    k::IPPOOL,
    k::IP_ADDRESS,
    k::NODE,
    k::SNAPSHOT,
    k::STORAGE_POOL,
    k::GITOPS_SOURCE,
    k::PIPELINE,
    k::COMPUTE_PLACEMENT,
    k::TELEMETRY,
    k::WORKLOAD,
    k::ENVIRONMENT,
    k::CLUSTER,
    k::STACK,
];

/// Fields of NESTED types that serde accepts under a second name, as
/// `(def, canonical, alias)`.
///
/// **schemars does not see `#[serde(alias = ...)]`** — only `rename`. A nested
/// type has no accept list, so nothing put the second spelling anywhere; the
/// top of a Kind has one, and the alias there was published as `{}` (see
/// `TOP_ALIASES`).
///
/// Found by validating `examples/` against the generated schema, which rejected
/// `examples/cluster/kubernetescluster.yaml` — a published, working manifest — with «'ip' is a
/// required property», five times over. `address` is the CANONICAL name in the
/// templates and `ip` is the compatibility spelling, so the schema was demanding
/// the one nobody is told to write.
///
/// `ShareBlock.storageRef` is the spelling `kind: ShareVolume` used for `from`.
const NESTED_ALIASES: &[(&str, &str, &str)] = &[
    ("HostSpec", "ip", "address"),
    ("SshSpec", "key", "keyPath"),
    ("ShareBlock", "from", "storageRef"),
    // `type` is REQUIRED, so the published schema refused `extraNics:
    // [{kind: bridge}]` — a spelling serde takes — for a missing `type`.
    ("ExtraNicSpec", "type", "kind"),
    ("ExtraDiskSpec", "readOnly", "read_only"),
];

/// Fields at the TOP of a Kind's spec that serde accepts under a second name,
/// as `(def, canonical, alias)`.
///
/// The accept list injected by the strictness loop already carries both
/// spellings, which is why this was once thought to «cost nothing». It cost
/// the closed forms: the loop put the alias in as `{}`, so once the canonical
/// name gained a shape the alias walked around it — `restartPolicy: alway`
/// refused by the published `pattern`, `restart: alway` green-ticked;
/// `extraNics: [{type: brige}]` refused by the `enum`, `extra_nics:` with the
/// same typo green-ticked; `vcpus_max: -1` free of the `minimum`. The engine
/// refused all of them, because both spellings land in ONE field.
///
/// Every key of an accept list that the struct does not describe has to be in
/// this table or in `OPEN_TOP_KEYS`: `manifest_schema` refuses to publish an
/// unclassified one, so a new alias cannot reopen this by being forgotten.
const TOP_ALIASES: &[(&str, &str, &str)] = &[
    ("ContainerSpec", "restartPolicy", "restart"),
    ("NetworkSpec", "wgIp", "wg_ip"),
    ("VolumeSpec", "mountOptions", "options"),
    ("VmSpec", "allowMacSpoofing", "allow_mac_spoofing"),
    ("VmSpec", "bootOrder", "boot_order"),
    ("VmSpec", "cpuAffinity", "cpu_affinity"),
    ("VmSpec", "cpuModel", "cpu_model"),
    ("VmSpec", "cpuTopology", "cpu_topology"),
    ("VmSpec", "extraDisks", "extra_disks"),
    ("VmSpec", "extraNics", "extra_nics"),
    ("VmSpec", "libvirtXml", "libvirt_xml"),
    ("VmSpec", "libvirtXmlOverlay", "libvirt_xml_overlay"),
    ("VmSpec", "memoryMax", "memory_max"),
    ("VmSpec", "netMode", "net_mode"),
    ("VmSpec", "requiredCapabilities", "required_capabilities"),
    ("VmSpec", "restartPolicy", "restart_policy"),
    ("VmSpec", "sshKeys", "ssh_keys"),
    ("VmSpec", "userData", "user_data"),
    ("VmSpec", "vcpusMax", "vcpus_max"),
];

/// Keys of an accept list that the struct does not describe and that are NOT
/// a second spelling of a field, as `(def, key)`. They stay published as `{}`
/// because what they hold is checked by the load, not by a struct schemars sees:
///
/// - the grouped forms (`resources:`, `security:`, `limits:`, `storage:` on a
///   Container; `resources:`, `boot:`, `cloudInit:`, `libvirt:` on a VM) are
///   hoisted to flat fields before the struct is deserialized;
/// - `provider` on a Network and a VM is read from the raw document (ADR-0071);
/// - `create`, `actuate` and `placement` on a ComputePlacement are refused BY
///   NAME with a directed message (ADR-0141), which a `false` here would trade
///   for a bare «unknown property».
const OPEN_TOP_KEYS: &[(&str, &str)] = &[
    ("ContainerSpec", "limits"),
    ("ContainerSpec", "resources"),
    ("ContainerSpec", "security"),
    ("ContainerSpec", "storage"),
    ("NetworkSpec", "provider"),
    ("VmSpec", "boot"),
    ("VmSpec", "cloudInit"),
    ("VmSpec", "libvirt"),
    ("VmSpec", "provider"),
    ("VmSpec", "resources"),
    ("ComputePlacementSpec", "actuate"),
    ("ComputePlacementSpec", "create"),
    ("ComputePlacementSpec", "placement"),
];

/// Blocks NESTED inside a typed spec that the load closes with an accept list
/// of their own, as `(owner def, nested def, accept list)`.
///
/// The top-level strictness below closes only the Kind's own spec. The load
/// goes one level further for a Volume (`volume::warn_unknown_nested`, ADR-0069
/// D1): `nfs: { readOnlyy: true }` is refused before any effect. Without this
/// the schema stayed permissive there and an editor green-ticked the very typo
/// `validate` and `apply` refuse. The lists are the SAME constants the load
/// counts with, so the two cannot disagree on a key.
const NESTED_STRICT: &[(&str, &str, &[&str])] = &[
    ("VolumeSpec", "NetShareSpec", storage::NET_SHARE_FIELDS),
    ("VolumeSpec", "ShareBlock", volume::SHARE_BLOCK_FIELDS),
    ("VolumeSpec", "ProvisionSpec", provision::PROVISION_FIELDS),
    ("VolumeSpec", "TrueNasSpec", provision::TRUENAS_FIELDS),
    ("VolumeSpec", "ShareSpec", provision::TRUENAS_SHARE_FIELDS),
    ("VolumeSpec", "OwnerSpec", provision::OWNER_FIELDS),
];

/// The refusal for a Kind with no typed spec.
///
/// Shared by `schema print --kind` and `explain` so the two cannot drift, and it
/// carries a DIRECTED hint where there is one: told only «no typed schema for
/// Storage», a reader looks for the bug in their manifest, when the answer is
/// that the Kind has a current spelling and this is not it.
fn no_typed_schema(kind: &str) -> Error {
    Error::Invalid(format!(
        "no typed schema for '{kind}'{} — Kinds with one: {}",
        untyped_hint(kind),
        TYPED_KINDS.join(", ")
    ))
}

/// Why a Kind this engine KNOWS has no typed schema, or `""` for a name it does
/// not know at all (a typo, where the list above is the whole answer).
///
/// Split out so `every_known_kind_has_a_schema_or_a_hint` can require one: a Kind
/// added to `cmd::kinds` and forgotten here would answer «no typed schema for
/// X», which reads as a defect in the manifest when the truth is a property of
/// the Kind. Same shape as `not_converged_reason` and `no_teardown_reason`.
fn untyped_hint(kind: &str) -> &'static str {
    if kind.eq_ignore_ascii_case(k::SHARE_VOLUME) {
        return " — `kind: ShareVolume` is the deprecated spelling: write `kind: Volume` with a \
                `share: {from: ...}` block, which is what it is rewritten to at load";
    }
    if kind.eq_ignore_ascii_case(k::STORAGE) {
        return " — `kind: Storage` is the deprecated spelling: write `kind: Volume` with an \
                `nfs:`/`cifs:`/`webdav:` block, which is what it is rewritten to at load";
    }
    // There was a third branch here, for a `Form::Reserved` Kind — one declared
    // at v1beta1 with no apply yet, and so deliberately without a typed spec.
    // The variant has no constructor any more (`IPAddress`, `Snapshot`, `Config`
    // and `Node` are all live), which made this branch unreachable: no Kind could
    // match it, and the hint it returned could not be printed. It went with the
    // variant. The day a Kind is declared ahead of its apply again, both come
    // back together — the hint exists so such a Kind does not read as a forgotten
    // one, and that reason is unchanged.
    ""
}

#[derive(Subcommand)]
pub enum SchemaCmd {
    /// Print the JSON Schema of the manifest (all Kinds, or one).
    Print {
        /// Only this Kind's spec (e.g. `Container`).
        #[arg(long)]
        kind: Option<String>,
    },
}

/// The typed spec of one Kind: its schema, the `$defs` key schemars generates
/// for it, and the accept list the unknown-field guard uses. `None` for a Kind
/// with no typed spec.
///
///         // The middle element is the `$defs` key schemars will generate, which is
///         // the Rust TYPE name and not the Kind. It used to be guessed as
///         // `format!("{kind}Spec")` further down, and the guess held only while
///         // every typed Kind happened to be named after its struct. It stops
///         // holding here — `FirewallPolicy` is `FwDocSpec`, `HTTPRoute` is
///         // `HttpRouteSpec` — and the failure mode was silent: the strictness loop
///         // did `continue` on a miss, so the Kind entered the schema WITHOUT
///         // `additionalProperties: false` and nothing said so. That is the exact
///         // shape this schema exists to abolish, so the name is now written down
///         // next to the type it belongs to, and a miss is a hard error.
fn typed_spec_parts(
    generator: &mut SchemaGenerator,
    kind: &str,
) -> Option<(serde_json::Value, &'static str, &'static [&'static str])> {
    let (spec, def_name, accepted) = match kind {
        k::RUNTIME_POLICY => (
            generator.subschema_for::<super::policy::RuntimePolicySpec>(),
            "RuntimePolicySpec",
            super::policy::RUNTIME_POLICY_SPEC_FIELDS,
        ),
        k::CONTAINER => (
            generator.subschema_for::<super::container::ContainerSpec>(),
            "ContainerSpec",
            super::container::CONTAINER_SPEC_FIELDS,
        ),
        k::POD => (
            generator.subschema_for::<super::application::ReplicatedPodSpec>(),
            "ReplicatedPodSpec",
            super::application::REPLICATED_POD_SPEC_FIELDS,
        ),
        k::APPLICATION => (
            generator.subschema_for::<super::application::ReplicatedPodSpec>(),
            "ReplicatedPodSpec",
            super::application::REPLICATED_POD_SPEC_FIELDS,
        ),
        k::JOB => (
            generator.subschema_for::<super::job::JobSpec>(),
            "JobSpec",
            super::container::POD_SPEC_FIELDS,
        ),
        k::VOLUME => (
            generator.subschema_for::<super::volume::VolumeSpec>(),
            "VolumeSpec",
            super::volume::VOLUME_SPEC_FIELDS,
        ),
        k::OBJECT_STORAGE => (
            generator.subschema_for::<super::objectstorage::ObjectStorageSpec>(),
            "ObjectStorageSpec",
            super::objectstorage::OBJECT_STORAGE_SPEC_FIELDS,
        ),
        k::NETWORK => (
            generator.subschema_for::<super::network::NetworkSpec>(),
            "NetworkSpec",
            super::network::NETWORK_SPEC_FIELDS,
        ),
        // `Vm` joins the typed Kinds: it is the largest spec in the manifest
        // (34 fields) and was the one an editor could say nothing about.
        // The accept list is `VM_SPEC_FIELDS`, which also carries the
        // grouped-form keys (`resources:`/`boot:`/`cloudInit:`/`libvirt:`) —
        // hoisted to flat fields before `VmSpec` is deserialized, so they
        // exist in a valid manifest and not in the struct.
        k::VM => (
            generator.subschema_for::<super::vm::VmSpec>(),
            "VmSpec",
            super::vm::VM_SPEC_FIELDS,
        ),
        k::SECRET => (
            generator.subschema_for::<super::secret::SecretSpec>(),
            "SecretSpec",
            super::secret::SECRET_SPEC_FIELDS,
        ),
        k::ENVIRONMENT => (
            generator.subschema_for::<super::environment::EnvironmentSpec>(),
            "EnvironmentSpec",
            super::environment::ENVIRONMENT_SPEC_FIELDS,
        ),
        k::CONFIG => (
            generator.subschema_for::<super::config_kind::ConfigSpec>(),
            "ConfigSpec",
            super::config_kind::CONFIG_SPEC_FIELDS,
        ),
        k::PIPELINE => (
            generator.subschema_for::<super::pipeline::PipelineSpec>(),
            "PipelineSpec",
            super::pipeline::PIPELINE_SPEC_FIELDS,
        ),
        k::TELEMETRY => (
            generator.subschema_for::<super::telemetry::TelemetrySpec>(),
            "TelemetrySpec",
            super::telemetry::TELEMETRY_SPEC_FIELDS,
        ),
        k::COMPUTE_PLACEMENT => (
            generator.subschema_for::<super::compute_placement::ComputePlacementSpec>(),
            "ComputePlacementSpec",
            super::compute_placement::COMPUTE_PLACEMENT_SPEC_FIELDS,
        ),
        k::IMAGE => (
            generator.subschema_for::<super::image::ImageSpec>(),
            "ImageSpec",
            super::image::IMAGE_SPEC_FIELDS,
        ),
        k::APP => (
            generator.subschema_for::<super::app::AppSpec>(),
            "AppSpec",
            super::app::APP_SPEC_FIELDS,
        ),
        k::GATEWAY => (
            generator.subschema_for::<super::tunnel::TunnelSpec>(),
            "TunnelSpec",
            super::tunnel::TUNNEL_SPEC_FIELDS,
        ),
        k::DEPENDENCY => (
            generator.subschema_for::<super::dependency::DependencySpec>(),
            "DependencySpec",
            super::dependency::DEPENDENCY_SPEC_FIELDS,
        ),
        k::NETWORK_ROUTE => (
            generator.subschema_for::<super::netroute::NetworkRouteSpec>(),
            "NetworkRouteSpec",
            super::netroute::NETWORK_ROUTE_SPEC_FIELDS,
        ),
        k::SERVICE => (
            generator.subschema_for::<super::service::ServiceSpec>(),
            "ServiceSpec",
            super::service::SERVICE_SPEC_FIELDS,
        ),
        k::GITOPS_SOURCE => (
            generator.subschema_for::<super::gitops::GitOpsSourceSpec>(),
            "GitOpsSourceSpec",
            super::gitops::GITOPS_SOURCE_SPEC_FIELDS,
        ),
        k::IPPOOL => (
            generator.subschema_for::<super::ippool::IpPoolSpec>(),
            "IpPoolSpec",
            super::ippool::IPPOOL_SPEC_FIELDS,
        ),
        k::IP_ADDRESS => (
            generator.subschema_for::<super::ipaddress::IpAddressSpec>(),
            "IpAddressSpec",
            super::ipaddress::IP_ADDRESS_SPEC_FIELDS,
        ),
        k::NODE => (
            generator.subschema_for::<super::node::NodeSpec>(),
            "NodeSpec",
            super::node::NODE_SPEC_FIELDS,
        ),
        k::SNAPSHOT => (
            generator.subschema_for::<super::snapshot::SnapshotSpec>(),
            "SnapshotSpec",
            super::snapshot::SNAPSHOT_SPEC_FIELDS,
        ),
        k::STORAGE_POOL => (
            generator.subschema_for::<super::storage_pool::StoragePoolSpec>(),
            "StoragePoolSpec",
            super::storage_pool::STORAGE_POOL_SPEC_FIELDS,
        ),
        k::HTTP_ROUTE => (
            generator.subschema_for::<super::httproute::HttpRouteSpec>(),
            "HttpRouteSpec",
            super::httproute::HTTP_ROUTE_SPEC_FIELDS,
        ),
        k::INGRESS => (
            generator.subschema_for::<super::httproute::IngressSpec>(),
            "IngressSpec",
            super::httproute::INGRESS_SPEC_FIELDS,
        ),
        // `Egress` used to share this arm: one struct, two Kinds, both
        // listed because the schema describes what is ACCEPTED. v0.65.0
        // removed the Kind and the arm outlived it — see
        // [`no_typed_kind_outlives_its_removal`].
        k::FIREWALL_POLICY => (
            generator.subschema_for::<super::firewall::FwDocSpec>(),
            "FwDocSpec",
            super::firewall::FW_SPEC_FIELDS,
        ),
        k::NETWORK_ACCESS_RULE => (
            generator.subschema_for::<super::network_access_rule::NetworkAccessRuleSpec>(),
            "NetworkAccessRuleSpec",
            super::network_access_rule::NETWORK_ACCESS_RULE_SPEC_FIELDS,
        ),
        k::NETWORK_GATEWAY => (
            generator.subschema_for::<super::network_gateway::NetworkGatewaySpec>(),
            "NetworkGatewaySpec",
            super::network_gateway::NETWORK_GATEWAY_SPEC_FIELDS,
        ),
        k::NETWORK_ZONE => (
            generator.subschema_for::<super::network_zone::NetworkZoneSpecDoc>(),
            "NetworkZoneSpecDoc",
            super::network_zone::NETWORK_ZONE_SPEC_FIELDS,
        ),
        k::SYSTEM_CONTAINER => (
            generator.subschema_for::<super::system_container::SystemContainerSpecDoc>(),
            "SystemContainerSpecDoc",
            super::system_container::SYSTEM_CONTAINER_SPEC_FIELDS,
        ),
        k::WORKLOAD => (
            generator.subschema_for::<super::workload::WorkloadSpec>(),
            "WorkloadSpec",
            super::workload::WORKLOAD_SPEC_FIELDS,
        ),
        k::CLUSTER => (
            generator.subschema_for::<super::cluster::ClusterSpec>(),
            "ClusterSpec",
            super::cluster::CLUSTER_SPEC_FIELDS,
        ),
        _ => return None,
    };
    // `kind: Container` has TWO valid spec shapes: the flat one, and the
    // k8s Pod shape (`spec.containers[]`, still limited to one container).
    // `container::apply` picks between them by the presence of
    // `spec.containers`, so the schema has to offer both — describing only
    // the flat one would reject `examples/compute/pod.yaml`, which is a documented,
    // working manifest.
    let spec = if kind == k::CONTAINER {
        let pod = generator.subschema_for::<super::container::PodSpec>();
        serde_json::json!({ "anyOf": [spec, pod] })
    } else {
        serde_json::to_value(spec).unwrap_or(serde_json::json!({}))
    };
    Some((spec, def_name, accepted))
}

/// The `StackSpec` definition: one array per group, each item typed against the
/// spec of the Kind the group holds.
///
/// **The groups come off the Kind table** (`stack_groups`), like everything else
/// about a Stack. Before this, `StackItem.spec` was «anything» — a typo INSIDE a
/// child (`imgae:` in a container) passed the schema and the editor and only
/// showed at apply, which is exactly the mistake this schema exists to catch.
/// Item shape mirrors `manifest::StackItem`, and is closed for the same reason
/// every spec is: `nmae:` would otherwise validate and be dropped.
///
/// The children's own definitions are registered through [`typed_spec_parts`],
/// so they are the SAME `$defs` the top-level Kinds use, not copies. `register`
/// is set when only the Stack is being printed (`explain Stack…`), where the
/// strictness of those defs would otherwise never be applied.
fn stack_spec_schema(
    generator: &mut SchemaGenerator,
    register: bool,
    strict: &mut Vec<(String, &'static str, &'static [&'static str])>,
) -> serde_json::Value {
    let mut props = serde_json::Map::new();
    for (group, kind) in super::kinds::stack_groups() {
        let item_spec = match typed_spec_parts(generator, kind) {
            Some((spec, def_name, accepted)) => {
                if register && !strict.iter().any(|(k, _, _)| k == kind) {
                    strict.push((kind.to_string(), def_name, accepted));
                }
                spec
            }
            None => serde_json::json!({}),
        };
        props.insert(
            group.to_string(),
            serde_json::json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["name"],
                    "additionalProperties": false,
                    "properties": {
                        "name": { "type": "string" },
                        "namespace": { "type": "string" },
                        "labels": { "type": "object", "additionalProperties": { "type": "string" } },
                        "annotations": { "type": "object", "additionalProperties": { "type": "string" } },
                        "spec": item_spec,
                    },
                },
            }),
        );
    }
    // The old spellings take the schema of the group they stand for.
    for (old, canonical) in super::kinds::STACK_GROUP_ALIASES {
        if let Some(v) = props.get(*canonical).cloned() {
            props.insert((*old).to_string(), v);
        }
    }
    props.insert(
        "compose".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "A compose file, relative to this manifest, whose services, volumes and networks lower into this Stack's Pods, Volumes and Networks when it loads (ADR-0127).",
        }),
    );
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": props,
    })
}

/// Builds the schema document for the whole manifest.
///
/// Shape: the four envelope fields every document has, plus an `allOf` of
/// `if kind == X then spec: <X's schema>` — which is what lets ONE `$schema`
/// cover a multi-document manifest, since each document selects its own spec by
/// its `kind`.
fn manifest_schema(only: Option<&str>) -> Result<serde_json::Value> {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let mut branches = Vec::new();
    let mut strict: Vec<(String, &str, &[&str])> = Vec::new();
    let mut stack_def: Option<serde_json::Value> = None;
    for kind in TYPED_KINDS {
        if let Some(k) = only {
            if !k.eq_ignore_ascii_case(kind) {
                continue;
            }
        }
        let (spec, def_name, accepted) = if *kind == k::STACK {
            let def = stack_spec_schema(&mut generator, only.is_some(), &mut strict);
            stack_def = Some(def);
            (
                serde_json::json!({ "$ref": "#/$defs/StackSpec" }),
                "StackSpec",
                super::manifest::stack_spec_fields(),
            )
        } else {
            match typed_spec_parts(&mut generator, kind) {
                Some(parts) => parts,
                None => continue,
            }
        };
        strict.push((kind.to_string(), def_name, accepted));
        // The branch pins the Kind's OWN apiVersion as well as its spec. The
        // engine already does (`api_version_accepted`): a `kind: Pod` under
        // `networking.delonix.io/v1alpha1` is refused, naming the group it
        // belongs to. A schema that checked only the spec would green-light the
        // wrong group and leave the engine to say no later.
        let group = super::kinds::facts(kind)
            .map(|f| f.api_version)
            .unwrap_or(super::manifest::LEGACY_API_VERSION);
        branches.push(serde_json::json!({
            "if": { "properties": { "kind": { "const": kind } }, "required": ["kind"] },
            "then": {
                "properties": {
                    "spec": spec,
                    "apiVersion": { "enum": [group, super::manifest::LEGACY_API_VERSION] },
                },
            },
        }));
    }
    if branches.is_empty() {
        return Err(no_typed_schema(only.unwrap_or("?")));
    }
    let mut defs = generator.take_definitions(false);
    if let Some(def) = stack_def {
        defs.insert("StackSpec".to_string(), def);
    }
    // Teach the schema the second spelling of every aliased nested field (see
    // `NESTED_ALIASES`). The alias gets the SAME subschema as the canonical
    // field — they deserialize into one place, so describing them differently
    // would be describing something the engine cannot do — and a REQUIRED field
    // becomes «one of the two», rather than dropping the requirement, which
    // would let a host entry with neither spelling validate clean and then fail
    // at apply.
    //
    // «One of», not «at least one»: serde refuses the field written under BOTH
    // spellings (`duplicate field`), so `anyOf` here green-ticked
    // `share: {from: x, storageRef: x}`, which `plan` refuses. An optional field
    // gets the same rule without the requirement: never both.
    //
    // The TOP of a Kind goes through the same door (`TOP_ALIASES`), and there a
    // canonical name missing from the struct is loud: a wrong row would leave
    // the alias as `{}` again, which is the gap that table closes.
    let nested = NESTED_ALIASES.iter().map(|a| (a, false));
    let top = TOP_ALIASES.iter().map(|a| (a, true));
    for ((def_name, canonical, alias), is_top) in nested.chain(top) {
        let Some(obj) = defs.get_mut(*def_name).and_then(|d| d.as_object_mut()) else {
            continue;
        };
        let Some(sub) = obj
            .get("properties")
            .and_then(|p| p.get(*canonical))
            .cloned()
        else {
            if is_top {
                return Err(Error::Invalid(format!(
                    "internal: `TOP_ALIASES` names `{def_name}.{canonical}` and the \
                     struct has no such field — `{alias}` would be published as `{{}}`"
                )));
            }
            continue;
        };
        if let Some(props) = obj.get_mut("properties").and_then(|p| p.as_object_mut()) {
            props.insert((*alias).to_string(), sub);
        }
        let required = obj
            .get("required")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        let (keyword, rule) = if required.iter().any(|x| x.as_str() == Some(*canonical)) {
            let rest: Vec<_> = required
                .into_iter()
                .filter(|x| x.as_str() != Some(*canonical))
                .collect();
            obj.insert("required".into(), serde_json::Value::Array(rest));
            (
                "oneOf",
                serde_json::json!([
                    { "required": [canonical] },
                    { "required": [alias] },
                ]),
            )
        } else {
            // Several optional aliases on one type (`VmSpec` has sixteen) share
            // ONE `not`: «none of these pairs is written whole». A second `not`
            // key cannot exist, and overwriting the first would reopen it.
            let pair = serde_json::json!({ "required": [canonical, alias] });
            let rule = match obj.remove("not") {
                None => pair,
                Some(mut prev) => match prev.get_mut("anyOf").and_then(|a| a.as_array_mut()) {
                    Some(pairs) => {
                        pairs.push(pair);
                        prev
                    }
                    None => serde_json::json!({ "anyOf": [prev, pair] }),
                },
            };
            obj.insert("not".into(), rule);
            continue;
        };
        // One REQUIRED aliased field per type today. A second would overwrite
        // the first `oneOf` and reopen it, so it has to be written as an `allOf`
        // first.
        if obj.insert(keyword.into(), rule).is_some() {
            return Err(Error::Invalid(format!(
                "internal: `{def_name}` already has a `{keyword}` — a second aliased \
                 field would overwrite the first one's rule"
            )));
        }
    }
    // **A typo in a field name is the number-one mistake when writing a
    // manifest**, and without this the schema does not catch it: JSON Schema
    // allows unknown properties unless told otherwise, so `restartPolicyy`
    // validates clean and then does nothing at apply time.
    //
    // The engine already refuses to be silent about it (`warn_unknown_fields`).
    // The accept list is taken from the SAME `*_SPEC_FIELDS` constants that
    // warning uses, rather than from the generated properties, for one concrete
    // reason: the grouped Container form (`resources:`/`security:`/`storage:`/
    // `limits:`) is hoisted to flat fields BEFORE `ContainerSpec` is ever
    // deserialized, so those keys exist in a valid manifest and do not exist in
    // the struct. Deriving strictness from the struct alone would flag correct
    // manifests — a false positive, which is worse than the gap it closes.
    for (kind, def_name, accepted) in &strict {
        let Some(obj) = defs.get_mut(*def_name).and_then(|d| d.as_object_mut()) else {
            // Loud on purpose. The previous `continue` here meant a Kind whose
            // struct name did not match the guess got NO strictness at all and
            // said nothing — a typo in one of its fields would then validate
            // clean, which is the single thing this block exists to prevent.
            return Err(Error::Invalid(format!(
                "internal: kind '{kind}' names `{def_name}` in $defs and it is not there — \
                 the schema would accept unknown fields for it"
            )));
        };
        if let Some(props) = obj.get_mut("properties").and_then(|p| p.as_object_mut()) {
            for name in *accepted {
                // A key the struct does not describe is either a second
                // spelling (given its field's shape above) or deliberately open.
                // Anything else is refused here rather than published as `{}`:
                // that is how nineteen aliases walked around every closed form
                // the canonical names had gained.
                if !props.contains_key(*name) && !OPEN_TOP_KEYS.contains(&(*def_name, *name)) {
                    return Err(Error::Invalid(format!(
                        "internal: `{def_name}` accepts `{name}` and nothing describes it — \
                         classify it in `TOP_ALIASES` or `OPEN_TOP_KEYS`"
                    )));
                }
                props
                    .entry(name.to_string())
                    .or_insert_with(|| serde_json::json!({}));
            }
            // `network` and `env` accept TWO shapes each (see
            // `normalize_container_spec`): the flat one the struct describes, and
            // a mapping that is hoisted before the struct ever sees it. The
            // struct only knows the first, so widening them here is what keeps a
            // valid manifest from being flagged.
            //
            // Found by validating `examples/` against the schema, which is the
            // only reason this is a note and not a shipped false positive.
            // `Vm` has the same duality in `network`: a plain string in the flat
            // form, a mapping in the grouped one (`normalize_vm_spec`). Found the
            // same way as the Container case — by validating `examples/` against
            // the generated schema, where `examples/compute/virtualmachine.yaml` was rejected for a
            // shape the engine accepts.
            // `Dependency.to` is the same duality by a different mechanism: a
            // `deserialize_with = "string_or_vec"` that takes `to: db` as well
            // as `to: [db, cache]`. schemars describes the DECLARED type
            // (`Vec<String>`) and cannot see the custom deserializer, so the
            // scalar form — the one `examples/networking/dependency.yaml` uses — would be
            // rejected for a shape the engine accepts.
            //
            // The SECOND shape is named per field rather than assumed to be an
            // object: `to:` widens to a plain string, and widening it to an
            // object instead would have kept rejecting the very form the example
            // uses while looking like it had been handled.
            let dual_shaped: &[(&str, &str)] = match kind.as_str() {
                k::CONTAINER => &[("network", "object"), ("env", "object")],
                k::VM => &[("network", "object")],
                k::DEPENDENCY => &[("to", "string")],
                // The selection-only scalar, or `{ type, spec }` (ADR-0071).
                k::GATEWAY | k::NETWORK_GATEWAY => &[("provider", "object")],
                _ => &[],
            };
            for (dual, other) in dual_shaped.iter().copied() {
                if let Some(existing) = props.get(dual).cloned() {
                    props.insert(
                        dual.to_string(),
                        serde_json::json!({ "anyOf": [existing, { "type": other }] }),
                    );
                }
            }
        }
        obj.insert(
            "additionalProperties".into(),
            serde_json::Value::Bool(false),
        );
    }
    // The nested blocks (see `NESTED_STRICT`). Only where their owner is in the
    // schema — `schema print --kind Container` has no Volume blocks to close —
    // and loud when the owner is there and the block is not, for the same
    // reason as the top-level loop: a renamed struct would otherwise leave the
    // block open and say nothing.
    for (owner, def_name, accepted) in NESTED_STRICT {
        if !defs.contains_key(*owner) {
            continue;
        }
        let Some(obj) = defs.get_mut(*def_name).and_then(|d| d.as_object_mut()) else {
            return Err(Error::Invalid(format!(
                "internal: `{owner}` nests `{def_name}` and it is not in $defs — \
                 the schema would accept unknown fields inside it"
            )));
        };
        if let Some(props) = obj.get_mut("properties").and_then(|p| p.as_object_mut()) {
            for name in *accepted {
                props
                    .entry(name.to_string())
                    .or_insert_with(|| serde_json::json!({}));
            }
        }
        obj.insert(
            "additionalProperties".into(),
            serde_json::Value::Bool(false),
        );
    }
    // **Without these two enums the whole `allOf` below is advisory.** A branch
    // only fires when its `if` matches, so a document whose `kind` matches NO
    // branch satisfies every `then` vacuously and validates clean — `Contaner`,
    // `Banana` and a Kind removed three versions ago all passed. Measured
    // against the published schema before this: `kind: Egress` validated with a
    // green tick while the engine refused it by name. An editor that disagrees
    // with the engine is worse than no editor check, because the green tick is
    // the thing people act on.
    //
    // Both lists are DERIVED — the spellings from `KIND_ALIASES` (the same table
    // `canonical_kind` resolves with) and the groups from the Kind registry — so
    // neither can drift from what the loader accepts.
    let mut kind_spellings: Vec<&str> = super::kinds::all().map(|f| f.kind).collect();
    for (spelling, canonical) in super::manifest::KIND_ALIASES {
        if super::kinds::facts(canonical).is_some() && !kind_spellings.contains(spelling) {
            kind_spellings.push(spelling);
        }
    }
    kind_spellings.sort_unstable();
    let mut api_versions: Vec<&str> = super::kinds::all().map(|f| f.api_version).collect();
    api_versions.push(super::manifest::LEGACY_API_VERSION);
    api_versions.sort_unstable();
    api_versions.dedup();
    // ADR-0088 A1: tag each top-level spec property that is a reconciled
    // comparison key with its static update class (`x-delonix-update`), so an
    // editor or a generator reads the class beside the field it governs. The
    // class is `reconcile::update_class` — the ONE classifier the diff reads.
    // Best-effort BY DESIGN: a reconciled key that is not a top-level schema
    // property (a derived or renamed field — the two namespaces do not fully
    // align, see ADR-0088's addendum) is left unannotated here; its class still
    // lives in `update_class`, which is the source of truth.
    let reconciled: std::collections::HashMap<&str, &[&str]> =
        super::stack::compared_fields_table().into_iter().collect();
    for (kind, def_name, _) in &strict {
        let Some(fields) = reconciled.get(kind.as_str()) else {
            continue;
        };
        let Some(props) = defs
            .get_mut(*def_name)
            .and_then(|d| d.get_mut("properties"))
            .and_then(|p| p.as_object_mut())
        else {
            continue;
        };
        for &field in *fields {
            let Some(p) = props.get_mut(field).and_then(|v| v.as_object_mut()) else {
                continue;
            };
            let (class, grow_only) = match delonix_stack::reconcile::update_class(kind, field) {
                delonix_stack::reconcile::UpdateClass::Live => ("live", false),
                delonix_stack::reconcile::UpdateClass::GrowOnly => ("live", true),
                delonix_stack::reconcile::UpdateClass::Replace => ("replace", false),
            };
            p.insert("x-delonix-update".into(), serde_json::json!(class));
            if grow_only {
                p.insert("x-delonix-grow-only".into(), serde_json::json!(true));
            }
        }
        // A second spelling is the SAME field, so it carries the same class —
        // `restart:` on a Container is a replace exactly as `restartPolicy:` is.
        for (_, canonical, alias) in TOP_ALIASES.iter().filter(|a| a.0 == *def_name) {
            let Some(c) = props.get(*canonical).cloned() else {
                continue;
            };
            let Some(a) = props.get_mut(*alias).and_then(|v| v.as_object_mut()) else {
                continue;
            };
            for key in ["x-delonix-update", "x-delonix-grow-only"] {
                if let Some(v) = c.get(key) {
                    a.insert(key.into(), v.clone());
                }
            }
        }
    }
    Ok(serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Delonix manifest (delonix.io/v1)",
        "type": "object",
        "required": ["apiVersion", "kind", "metadata"],
        "properties": {
            "apiVersion": { "enum": api_versions },
            "kind": { "enum": kind_spellings },
            "metadata": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string" },
                    "namespace": { "type": "string" },
                    "labels": { "type": "object", "additionalProperties": { "type": "string" } },
                    "annotations": { "type": "object", "additionalProperties": { "type": "string" } },
                },
            },
            "spec": { "type": "object" },
        },
        "allOf": branches,
        "$defs": defs,
    }))
}

pub fn run(action: SchemaCmd) -> Result<()> {
    match action {
        SchemaCmd::Print { kind } => {
            let s = manifest_schema(kind.as_deref())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&s)
                    .map_err(|e| Error::Invalid(format!("schema: {e}")))?
            );
            Ok(())
        }
    }
}

/// `delonix explain <kind>[.field[.field…]]` — the same schema, for a human.
///
/// Resolves `$ref`s as it walks, so a nested type reads like the YAML the user
/// is going to write rather than like the JSON Schema it comes from.
pub fn explain(path: &str, api_version: Option<&str>, json: bool) -> Result<()> {
    // A numbered code (ADR-0043) never parses as a Kind — no Kind is four digits —,
    // so one verb answers both «what is this field» and «what is this code».
    if let Some(number) = delonix_model::codes::parse(path) {
        return super::codes::explain(number, json);
    }
    if path == "codes" {
        return super::codes::list(json);
    }
    if json {
        return Err(Error::Invalid(
            super::po::t("--json applies to a code or to `codes`, not to a Kind").to_string(),
        ));
    }
    let (kind, rest) = match path.split_once('.') {
        Some((k, r)) => (k, Some(r)),
        None => (path, None),
    };
    // The registry resolves the plural and the shortnames too, so `explain po`
    // and `explain pods` reach `Pod` — before this, only the exact canonical
    // spelling did, which is not the one a caller has in their fingers after
    // typing `get pods`. One resolver for every verb is the point: a second
    // table of abbreviations here is how `po` starts meaning two things.
    //
    // A token the registry does not know falls through to the ORIGINAL refusal
    // on purpose: `no_typed_schema` carries a targeted hint (a Kind can be real
    // and still have no typed schema — `Storage` is rewritten into `Volume`),
    // and «no such resource kind» would read as a defect in the manifest when
    // it is a property of the Kind.
    let versions = super::plugin::find_kind(&super::util::state_root(), kind)?;
    let of_kind = |p: &super::plugin::Provided| p.kind.api_version.clone();
    let known: Vec<String> = versions.iter().map(of_kind).collect();
    if let Some(wanted) = api_version.filter(|v| !known.iter().any(|k| k == v)) {
        return Err(Error::Invalid(if known.is_empty() {
            super::po::t("--api-version chooses among the versions of a Kind a plugin adds").into()
        } else {
            super::po::tf(
                "no installed plugin has {kind} in '{version}' — there is: {known}",
                &[
                    ("kind", kind),
                    ("version", wanted),
                    ("known", &known.join(", ")),
                ],
            )
        }));
    }
    let chosen = versions
        .into_iter()
        .find(|p| api_version.is_none_or(|v| p.kind.api_version == v));
    if let Some(p) = chosen {
        let mut d = super::output::Describe::new();
        d.field(
            super::po::t("Plugin"),
            format!("{} {}", p.plugin, p.version),
        );
        d.field("apiVersion", &p.kind.api_version);
        let others: Vec<String> = known
            .into_iter()
            .filter(|v| *v != p.kind.api_version)
            .collect();
        if !others.is_empty() {
            d.field(super::po::t("Also in"), others.join(", "));
        }
        d.print();
        return explain_at(p.kind.schema, &serde_json::json!({}), &p.kind.kind, rest);
    }
    let asked = super::resource::resolve_kind(kind)
        .map(|f| f.kind)
        .unwrap_or(kind);
    let canon = TYPED_KINDS
        .iter()
        .find(|k| k.eq_ignore_ascii_case(asked))
        .ok_or_else(|| no_typed_schema(kind))?;
    let doc = manifest_schema(Some(canon))?;
    let defs = doc.get("$defs").cloned().unwrap_or(serde_json::json!({}));
    // The spec sits inside the `if/then` branch built above.
    let node = doc["allOf"][0]["then"]["properties"]["spec"].clone();
    explain_at(node, &defs, canon, rest)
}

/// Walks `rest` (`containers.image`) down from the schema of a Kind's `spec`,
/// and prints what is there.
fn explain_at(
    mut node: serde_json::Value,
    defs: &serde_json::Value,
    kind: &str,
    rest: Option<&str>,
) -> Result<()> {
    let mut trail = vec![kind.to_string(), "spec".to_string()];
    // `spec` itself is usually a `$ref` into `$defs`.
    node = deref(node, defs);
    // `spec.containers.image` — a list segment steps THROUGH the item type, the
    // way the user thinks about it, rather than making them type `items`.
    let segs: Vec<&str> = rest
        .map(|r| r.split('.').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    for (i, seg) in segs.iter().enumerate() {
        let next = node
            .get("properties")
            .and_then(|p| p.get(seg))
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("no field '{seg}' in {}", trail.join("."))))?;
        trail.push((*seg).to_string());
        node = deref(next, defs);
        // Step THROUGH a list only when there is more path to walk — the user
        // thinks `containers.image`, not `containers.items.image`. Doing it on
        // the LAST segment reported a list's ITEM type as the field's own type:
        // `explain Container.ports` answered `string` for an `array<string>`.
        if i + 1 < segs.len() {
            if let Some(items) = node.get("items").cloned() {
                node = deref(items, defs);
            }
        }
    }
    print_node(&trail.join("."), &node, defs);
    Ok(())
}

/// Follows a `$ref` into `$defs`, and picks the CANONICAL branch of an `anyOf`.
///
/// A Kind with two accepted spellings is an `anyOf` in the schema, which a
/// validator handles fine and a human reading `explain` cannot: the union has no
/// `properties` of its own, so walking it produced an empty answer and
/// `explain Container.ports` failed outright — a regression this very schema
/// work introduced when `kind: Container` gained the deprecated Pod spelling.
///
/// The FIRST branch is the canonical one by construction (`manifest_schema`
/// builds it that way), so `explain` describes the shape people should be
/// writing, not the union of everything still accepted.
fn deref(node: serde_json::Value, defs: &serde_json::Value) -> serde_json::Value {
    let node = match node.get("$ref").and_then(|r| r.as_str()) {
        Some(r) => {
            let name = r.rsplit('/').next().unwrap_or_default();
            defs.get(name).cloned().unwrap_or(node)
        }
        None => node,
    };
    // Only when the node has no `properties` of its own. An `anyOf` NEXT TO
    // properties is a constraint on one object (as the `oneOf` `NESTED_ALIASES`
    // writes to say «either `ip` or `address`»), not a choice between two shapes —
    // following it there would throw the whole object away and answer from a
    // bare `{"required": [...]}`, which is how `explain Cluster.controlPlane`
    // would have started reporting a type with no fields.
    if node.get("properties").is_some() {
        return node;
    }
    match node
        .get("anyOf")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first())
    {
        Some(first) => deref(first.clone(), defs),
        None => node,
    }
}

fn print_node(path: &str, node: &serde_json::Value, defs: &serde_json::Value) {
    let mut d = super::output::Describe::new();
    d.field(super::po::t("Path"), path);
    if let Some(t) = type_of(node) {
        d.field(super::po::t("Type"), t);
    }
    if let Some(desc) = node.get("description").and_then(|x| x.as_str()) {
        d.field(super::po::t("Description"), desc);
    }
    d.print();

    let Some(props) = node.get("properties").and_then(|p| p.as_object()) else {
        return;
    };
    let required: Vec<&str> = node
        .get("required")
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    println!();
    let mut t = super::output::Table::new(&["FIELD", "TYPE", "REQUIRED", "DESCRIPTION"]);
    for (name, sub) in props {
        let sub = deref(sub.clone(), defs);
        // First sentence only: `explain` is a map, not the manual. The full text
        // is in the JSON Schema, which is what the editor shows.
        let desc = sub
            .get("description")
            .and_then(|x| x.as_str())
            .map(|s| s.split(". ").next().unwrap_or(s).replace('\n', " "))
            .unwrap_or_default();
        t.row(vec![
            name.clone(),
            type_of(&sub).unwrap_or_else(|| "-".into()),
            if required.contains(&name.as_str()) {
                "yes".into()
            } else {
                "no".into()
            },
            desc,
        ]);
    }
    t.print();
}

/// A readable type name. JSON Schema spells an optional field as
/// `["string","null"]`, which is noise for someone writing YAML — the `null` is
/// dropped and the field's optionality is carried by the REQUIRED column
/// instead, where a reader looks for it.
fn type_of(node: &serde_json::Value) -> Option<String> {
    if let Some(items) = node.get("items") {
        return Some(format!(
            "array<{}>",
            type_of(items).unwrap_or_else(|| "object".into())
        ));
    }
    match node.get("type")? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(a) => {
            let names: Vec<&str> = a
                .iter()
                .filter_map(|x| x.as_str())
                .filter(|x| *x != "null")
                .collect();
            (!names.is_empty()).then(|| names.join("|"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-0088 A1: a reconciled comparison key that is a top-level spec property
    /// carries its static update class in the schema (`x-delonix-update`), and a
    /// grow-only field also carries `x-delonix-grow-only`. The class is whatever
    /// `reconcile::update_class` says — this proves the emission is wired and
    /// correct end to end, for a live field, a replace field and a grow-only one.
    #[test]
    fn reconciled_fields_carry_their_update_class_in_the_schema() {
        let s = manifest_schema(None).unwrap();
        let defs = s.get("$defs").unwrap();
        let class = |defn: &str, field: &str| -> Option<String> {
            defs.pointer(&format!("/{defn}/properties/{field}/x-delonix-update"))
                .and_then(|v| v.as_str())
                .map(String::from)
        };
        assert_eq!(class("ContainerSpec", "memory").as_deref(), Some("live"));
        assert_eq!(class("ContainerSpec", "image").as_deref(), Some("replace"));
        assert_eq!(
            class("SystemContainerSpecDoc", "rootfs").as_deref(),
            Some("live")
        );
        assert_eq!(
            defs.pointer("/SystemContainerSpecDoc/properties/rootfs/x-delonix-grow-only")
                .and_then(|v| v.as_bool()),
            Some(true),
            "a grow-only field is marked as such"
        );
    }

    /// The whole point of ADR-0007: the schema comes from the STRUCTS. If a
    /// field is renamed in Rust and nobody touches the docs, this is what
    /// notices — the previous arrangement (a hand-written `kinds.html`) could
    /// not, and did not, three separate times.
    #[test]
    fn the_schema_comes_from_the_structs_and_not_a_handmade_list() {
        let s = manifest_schema(None).unwrap();
        let defs = &s["$defs"];
        let c = &defs["ContainerSpec"]["properties"];
        assert!(c.get("image").is_some(), "{c:#?}");
        // The camelCase serde rename must survive into the schema — the schema
        // has to describe the YAML, not the Rust field names.
        assert!(
            c.get("restartPolicy").is_some(),
            "the schema must use the manifest spelling, not the Rust one"
        );
        assert!(c.get("restart_policy").is_none());
        // `image` is the one field a container cannot do without.
        let req = s["$defs"]["ContainerSpec"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(req.iter().any(|x| x == "image"), "{req:?}");
    }

    /// One `$schema` has to cover a multi-document manifest, so the spec is
    /// selected by the document's own `kind`.
    #[test]
    fn each_kind_selects_its_spec_by_its_own_kind() {
        let s = manifest_schema(None).unwrap();
        let branches = s["allOf"].as_array().unwrap();
        assert_eq!(branches.len(), TYPED_KINDS.len());
        let kinds: Vec<&str> = branches
            .iter()
            .filter_map(|b| b["if"]["properties"]["kind"]["const"].as_str())
            .collect();
        assert_eq!(kinds, TYPED_KINDS);
    }

    /// A Kind with no typed spec must SAY so. A schema that silently covered
    /// half the manifest would validate a typo into looking correct, which is
    /// worse than not validating.
    #[test]
    fn a_kind_with_no_typed_schema_is_refused_with_the_list_of_those_that_have_one() {
        // `Storage` is now the only case, and on purpose: it has no spec of its
        // own (it is rewritten into `kind: Volume`), so the refusal has to say
        // what to write instead — otherwise it reads as «nobody got there».
        let e = manifest_schema(Some("Storage")).unwrap_err().to_string();
        assert!(e.contains("Container"), "{e}");
        assert!(
            e.contains("kind: Volume"),
            "without the directed alternative: {e}"
        );
        assert!(explain("Storage", None, false).is_err());
        assert!(explain("Container.naoexiste", None, false).is_err());
    }

    /// The inverse of the test above, and the one that was missing: that one
    /// proves `Storage` has a hint, and nothing required the same of the NEXT Kind
    /// with no schema.
    ///
    /// A Kind added to `cmd::kinds` and forgotten here answers «no typed schema
    /// for X» — which reads as a defect in the manifest when it is a property of
    /// the Kind. Either it has a typed schema, or the obstacle is written down:
    /// the same requirement `not_converged_reason` and `no_teardown_reason`
    /// already make on the stack side.
    /// The `allOf` is advisory unless `kind` is closed at the top: a document
    /// matching no branch satisfies every `then` vacuously. Measured before the
    /// enum existed — `Contaner`, `Banana` and `Egress` all validated clean.
    #[test]
    fn a_kind_the_engine_does_not_know_is_refused() {
        let s = manifest_schema(None).unwrap();
        let accepted: Vec<&str> = s["properties"]["kind"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for bogus in ["Contaner", "Banana", "Egress", "Storage", "ShareVolume"] {
            assert!(
                !accepted.contains(&bogus),
                "the schema accepts `kind: {bogus}`, which the engine refuses — the \
                 editor would green-tick a manifest that cannot apply"
            );
        }
    }

    /// The other direction, and the one that turns a linter into noise: every
    /// spelling the LOADER resolves has to validate, or the schema flags a
    /// document the engine applies without complaint.
    #[test]
    fn every_spelling_the_loader_takes_is_taken_here() {
        let s = manifest_schema(None).unwrap();
        let accepted: Vec<&str> = s["properties"]["kind"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for (spelling, canonical) in super::super::manifest::KIND_ALIASES {
            if crate::cmd::kinds::facts(canonical).is_none() {
                continue; // alias of a removed Kind
            }
            assert!(
                accepted.contains(spelling),
                "`kind: {spelling}` resolves to {canonical} in the loader and the \
                 schema refuses it"
            );
        }
    }

    /// `api_version_accepted` refuses a Kind under another domain's group. The
    /// schema said `const: delonix.io/v1` and therefore refused every group the
    /// v0.64.0 rename introduced — flagging the spelling `api-resources`
    /// publishes as the canonical one.
    #[test]
    fn each_kind_carries_its_own_apiversion_group() {
        let s = manifest_schema(None).unwrap();
        let top: Vec<&str> = s["properties"]["apiVersion"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for f in crate::cmd::kinds::all() {
            assert!(
                top.contains(&f.api_version),
                "{} lives in {} and the schema does not accept that group",
                f.kind,
                f.api_version
            );
        }
        for b in s["allOf"].as_array().unwrap() {
            let kind = b["if"]["properties"]["kind"]["const"].as_str().unwrap();
            let allowed: Vec<&str> = b["then"]["properties"]["apiVersion"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            let own = crate::cmd::kinds::facts(kind).unwrap().api_version;
            assert_eq!(
                allowed,
                vec![own, super::super::manifest::LEGACY_API_VERSION],
                "{kind} should accept only its own group and the legacy one"
            );
        }
    }

    /// The gate below asks that every LIVE Kind has a schema. Nothing asked the
    /// reverse — that every typed Kind is still live — and that is the direction
    /// a removal breaks.
    ///
    /// Measured: v0.65.0 removed `kind: Egress` from the registry and the entry
    /// stayed here, so the published schema kept a branch for it. The engine
    /// refused the document and the schema validated it CLEAN — an editor
    /// checking against `docs/schema/v1/delonix.json` showed a green tick for a
    /// manifest that cannot apply. A validator that disagrees with the engine is
    /// worse than no validator: the green tick is the thing people act on.
    ///
    /// This is the same family as the three converging-Kind lists that drifted
    /// once already: a second list of Kinds, kept by hand, next to the registry
    /// that governs everything else.
    #[test]
    fn no_typed_kind_outlives_its_removal() {
        let live: Vec<&str> = crate::cmd::kinds::all().map(|f| f.kind).collect();
        for kind in TYPED_KINDS {
            assert!(
                live.contains(kind),
                "{kind} has a typed schema and is no longer in the registry — the \
                 published schema validates a Kind the engine refuses. Drop it \
                 from TYPED_KINDS in the SAME commit that drops it from \
                 `cmd::kinds`."
            );
        }
    }

    #[test]
    fn every_known_kind_has_a_schema_or_a_hint() {
        for f in crate::cmd::kinds::all() {
            if TYPED_KINDS.contains(&f.kind) {
                continue;
            }
            assert!(
                !untyped_hint(f.kind).is_empty(),
                "{} has neither a typed schema nor a hint — the refusal reads as \
                 «nobody got there». Either it joins TYPED_KINDS, or `untyped_hint` \
                 says what to write instead.",
                f.kind
            );
        }
    }

    /// The strictness has to hold for ALL typed Kinds, and the check is DERIVED
    /// from the `allOf` rather than a hand-kept list — it was a hand-kept list
    /// (`["ContainerSpec", "VolumeSpec", "NetworkSpec"]`) that let twelve Kinds
    /// enter the schema with nobody noticing.
    ///
    /// Before this the definition name was GUESSED (`format!("{kind}Spec")`) and a
    /// wrong guess did `continue` silently: the Kind entered without
    /// `additionalProperties: false` and a typo in one of its fields validated
    /// clean. `FirewallPolicy`/`FwDocSpec` and `HTTPRoute`/`HttpRouteSpec` are
    /// exactly the names where the guess stops holding.
    #[test]
    fn every_typed_kind_refuses_an_unknown_field() {
        let s = manifest_schema(None).unwrap();
        let defs = &s["$defs"];
        let branches = s["allOf"].as_array().unwrap();
        assert_eq!(branches.len(), TYPED_KINDS.len());
        for b in branches {
            let kind = b["if"]["properties"]["kind"]["const"].as_str().unwrap();
            let spec = deref(b["then"]["properties"]["spec"].clone(), defs);
            assert_eq!(
                spec["additionalProperties"],
                serde_json::Value::Bool(false),
                "{kind} accepts unknown fields — a typo would validate clean"
            );
        }
    }

    /// The load refuses an unknown key INSIDE a Volume block (ADR-0069 D1:
    /// `nfs: { readOnlyy: true }` is refused before any effect), and the schema
    /// has to give the same answer. It closed only `VolumeSpec` itself, so an
    /// editor checking against the published schema green-ticked `readOnlyy`
    /// while `validate` and `apply` refused it.
    ///
    /// The expected properties are the SAME allowlists the load counts with, so
    /// the schema cannot accept a key the load refuses nor refuse one it takes —
    /// `storageRef` included, the `ShareBlock` alias schemars cannot see.
    #[test]
    fn every_nested_volume_block_refuses_an_unknown_field() {
        let blocks: &[(&str, &[&str])] = &[
            ("NetShareSpec", super::storage::NET_SHARE_FIELDS),
            ("ShareBlock", super::volume::SHARE_BLOCK_FIELDS),
            ("ProvisionSpec", super::super::provision::PROVISION_FIELDS),
            ("TrueNasSpec", super::super::provision::TRUENAS_FIELDS),
            ("ShareSpec", super::super::provision::TRUENAS_SHARE_FIELDS),
            ("OwnerSpec", super::super::provision::OWNER_FIELDS),
        ];
        for only in [None, Some("Volume")] {
            let s = manifest_schema(only).unwrap();
            for (def_name, accepted) in blocks {
                let def = &s["$defs"][*def_name];
                assert_eq!(
                    def["additionalProperties"],
                    serde_json::Value::Bool(false),
                    "{def_name} accepts unknown fields ({only:?}) — the schema \
                     green-ticks a typo the load refuses"
                );
                let mut props: Vec<&str> = def["properties"]
                    .as_object()
                    .unwrap_or_else(|| panic!("{def_name} has no properties ({only:?})"))
                    .keys()
                    .map(String::as_str)
                    .collect();
                props.sort_unstable();
                let mut want = accepted.to_vec();
                want.sort_unstable();
                assert_eq!(
                    props, want,
                    "{def_name}: the schema's properties and the load's allowlist \
                     disagree ({only:?})"
                );
            }
        }
        // The alias must not drop the requirement: a share with neither
        // spelling would validate clean and fail at the load.
        let s = manifest_schema(Some("Volume")).unwrap();
        let share = &s["$defs"]["ShareBlock"];
        assert!(
            !share["required"]
                .as_array()
                .is_some_and(|r| r.iter().any(|x| x == "from")),
            "`from` is still required — `storageRef` alone would be refused"
        );
        assert!(
            !presence_admits(share, &[]),
            "a share with neither spelling validates: {share:#?}"
        );
    }

    /// Whether `node`'s presence keywords — `required`, and the `oneOf`/`anyOf`/
    /// `not` built from it — admit an object carrying exactly `keys`. Only what
    /// `NESTED_ALIASES` writes; the values' types are not looked at.
    fn presence_admits(node: &serde_json::Value, keys: &[&str]) -> bool {
        let required = node["required"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|k| k.as_str().is_some_and(|k| keys.contains(&k)));
        let any = node["anyOf"]
            .as_array()
            .is_none_or(|a| a.iter().any(|b| presence_admits(b, keys)));
        let one = node["oneOf"]
            .as_array()
            .is_none_or(|a| a.iter().filter(|b| presence_admits(b, keys)).count() == 1);
        let not = node.get("not").is_none_or(|n| !presence_admits(n, keys));
        required && any && one && not
    }

    /// The keys `node` requires other than `skip`, for `presence_admits`.
    fn required_besides<'a>(node: &'a serde_json::Value, skip: &[&str]) -> Vec<&'a str> {
        node["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|k| k.as_str())
            .filter(|k| !skip.contains(k))
            .collect()
    }

    /// `base` followed by `keys`.
    fn plus<'a>(base: &[&'a str], keys: &[&'a str]) -> Vec<&'a str> {
        [base, keys].concat()
    }

    /// serde refuses a field written under BOTH its spellings («duplicate field
    /// `from`»), so the schema has to as well. It said «at least one» (`anyOf`),
    /// and `share: {from: x, storageRef: x}` validated clean while `plan` refused
    /// it; `SshSpec` (optional `key`) had no constraint at all.
    #[test]
    fn a_nested_alias_is_one_spelling_or_the_other_never_both() {
        let s = manifest_schema(None).unwrap();
        for (def_name, canonical, alias) in NESTED_ALIASES {
            let def = &s["$defs"][*def_name];
            // The type's OTHER required fields (`ExtraDiskSpec.source`) are
            // present in every case, so only the two spellings are under test.
            let base = required_besides(def, &[canonical, alias]);
            assert!(
                presence_admits(def, &plus(&base, &[canonical])),
                "{def_name}: {def:#?}"
            );
            assert!(
                presence_admits(def, &plus(&base, &[alias])),
                "{def_name}: {def:#?}"
            );
            assert!(
                !presence_admits(def, &plus(&base, &[canonical, alias])),
                "{def_name} accepts `{canonical}` and `{alias}` together — the \
                 load refuses that as a duplicate field"
            );
        }
        // The engine's side, for the one aliased struct this module can reach.
        let both: std::result::Result<super::super::volume::ShareBlock, _> =
            serde_json::from_value(serde_json::json!({ "from": "a", "storageRef": "a" }));
        assert!(both.is_err(), "serde took both spellings: {both:?}");
    }

    /// The second spelling at the TOP of a Kind was published as `{}`, so every
    /// closed form the canonical name gained was one rename away from gone:
    /// `restart: alway` validated where `restartPolicy: alway` did not. The
    /// alias now carries the canonical field's shape, and writing both is
    /// refused as serde refuses it — without refusing two DIFFERENT aliased
    /// fields side by side, which the shared `not` could have done by mistake.
    #[test]
    fn a_top_level_alias_carries_its_fields_shape_and_is_never_written_with_it() {
        let s = manifest_schema(None).unwrap();
        for (def_name, canonical, alias) in TOP_ALIASES {
            let def = &s["$defs"][*def_name];
            let (c, a) = (&def["properties"][*canonical], &def["properties"][*alias]);
            assert!(
                c.as_object().is_some_and(|o| !o.is_empty()),
                "{def_name}.{canonical} has no shape to copy: {c:#?}"
            );
            assert_eq!(a, c, "{def_name}: `{alias}` is not shaped as `{canonical}`");
            let base = required_besides(def, &[canonical, alias]);
            assert!(
                presence_admits(def, &plus(&base, &[canonical])),
                "{def_name}: {def:#?}"
            );
            assert!(
                presence_admits(def, &plus(&base, &[alias])),
                "{def_name}: {def:#?}"
            );
            assert!(
                !presence_admits(def, &plus(&base, &[canonical, alias])),
                "{def_name} accepts `{canonical}` and `{alias}` together — the \
                 load refuses that as a duplicate field"
            );
        }
        // The concrete escape that started this: the pattern the canonical name
        // publishes now binds the old spelling too.
        let container = &s["$defs"]["ContainerSpec"]["properties"];
        assert!(
            container["restart"]["pattern"].is_string(),
            "{container:#?}"
        );
        let vm = &s["$defs"]["VmSpec"];
        assert!(vm["properties"]["extra_nics"] == vm["properties"]["extraNics"]);
        assert!(
            presence_admits(vm, &["cpu_model", "ssh_keys", "vcpusMax"]),
            "different aliased fields together are refused: {:#?}",
            vm["not"]
        );
    }

    /// Every key of an accept list that the struct does not describe is
    /// classified — an alias (shaped) or open on purpose (`{}`) — and every row
    /// of `OPEN_TOP_KEYS` still names such a key, so the list cannot keep a
    /// field open after the struct learned to describe it.
    #[test]
    fn every_key_published_without_a_shape_is_open_on_purpose() {
        let s = manifest_schema(None).unwrap();
        let mut open = Vec::new();
        for (def_name, def) in s["$defs"].as_object().unwrap() {
            if def["additionalProperties"] != serde_json::json!(false) {
                continue;
            }
            for (key, sub) in def["properties"].as_object().into_iter().flatten() {
                if sub == &serde_json::json!({}) {
                    open.push((def_name.as_str(), key.as_str()));
                }
            }
        }
        open.sort_unstable();
        let mut want = OPEN_TOP_KEYS.to_vec();
        want.sort_unstable();
        assert_eq!(open, want, "keys published as `{{}}` vs `OPEN_TOP_KEYS`");
    }

    /// The engine's side of `TOP_ALIASES`: serde refuses the field written under
    /// both spellings, so «never both» describes the load rather than tightening
    /// it. (An earlier measurement said the opposite; it was taken through a
    /// `stack validate` that ran no spec validator — #1529, #1531.)
    #[test]
    fn the_load_refuses_a_top_level_field_written_under_both_spellings() {
        let vm: std::result::Result<super::super::vm::VmSpec, _> =
            serde_json::from_value(serde_json::json!({
                "restartPolicy": "always", "restart_policy": "always"
            }));
        let err = vm.expect_err("serde took both spellings").to_string();
        assert!(err.contains("duplicate field"), "{err}");
        let c: std::result::Result<super::super::container::ContainerSpec, _> =
            serde_json::from_value(serde_json::json!({
                "restartPolicy": "always", "restart": "always"
            }));
        let err = c.expect_err("serde took both spellings").to_string();
        assert!(err.contains("duplicate field"), "{err}");
    }

    /// **schemars does not see `#[serde(alias = ...)]`**, only `rename`. The top
    /// of a Kind has an accept list (and `TOP_ALIASES`), but a NESTED type has no
    /// list at all — and `HostSpec` has the aggravating factor that the field is
    /// required.
    ///
    /// Found by validating `examples/` against the generated schema, which
    /// rejected `examples/cluster/kubernetescluster.yaml` — published and working — five times with
    /// «'ip' is a required property». `address` is the CANONICAL name in the
    /// templates, so the schema was demanding exactly what nobody is told to write.
    #[test]
    fn a_nested_field_alias_is_accepted_without_dropping_the_either_or_requirement() {
        let s = manifest_schema(Some("KubernetesCluster")).unwrap();
        let host = &s["$defs"]["HostSpec"];
        for spelling in ["ip", "address"] {
            assert!(
                host["properties"].get(spelling).is_some(),
                "`{spelling}` is not in the HostSpec schema"
            );
        }
        // Dropping the `required` is not enough: a host with NEITHER spelling
        // would validate clean and only fail at apply.
        assert!(
            !host["required"]
                .as_array()
                .is_some_and(|r| r.iter().any(|x| x == "ip")),
            "`ip` is still required — the example's `address` would be refused"
        );
        let alts = host["oneOf"]
            .as_array()
            .expect("the two alternatives are missing");
        assert_eq!(alts.len(), 2, "{host:#?}");
    }

    /// `deref` ALWAYS followed an `anyOf`. With the fix above, `HostSpec` gained
    /// an `anyOf` NEXT TO its `properties` — which is a constraint on an object,
    /// not a choice between two shapes — and following it threw the whole object
    /// away, answering from a bare `{"required": [...]}`: a type with no fields
    /// at all.
    #[test]
    fn an_anyof_next_to_properties_is_a_constraint_not_a_union() {
        let s = manifest_schema(Some("KubernetesCluster")).unwrap();
        let defs = &s["$defs"];
        let host = deref(defs["HostSpec"].clone(), defs);
        assert!(
            host.get("properties").is_some(),
            "the object was thrown away following the anyOf: {host:#?}"
        );
        // And the shape the `anyOf` REALLY describes — two spellings of a
        // `kind: Container` spec — is still walked through.
        assert!(explain("Container.ports", None, false).is_ok());
    }

    /// Walking into a list steps THROUGH the item type: the user thinks
    /// `containers.image`, not `containers.items.image`.
    #[test]
    fn explain_walks_a_list_without_requiring_items() {
        assert!(explain("Pod.containers", None, false).is_ok());
        assert!(explain("Pod.containers.image", None, false).is_ok());
    }

    #[test]
    fn type_of_hides_the_null_of_an_optional_field() {
        let opt = serde_json::json!({ "type": ["string", "null"] });
        assert_eq!(type_of(&opt).unwrap(), "string");
        let arr = serde_json::json!({ "type": "array", "items": { "type": "string" } });
        assert_eq!(type_of(&arr).unwrap(), "array<string>");
    }

    /// Every field a Kind's spec STRUCT has must also be in that Kind's
    /// `*_SPEC_FIELDS` — the list `manifest.rs` validates a document against.
    ///
    /// REGRESSION, found live 2026-12-05. `TunnelSpec` gained a `service`
    /// field; `expose --service` worked, because the CLI builds the spec
    /// directly, and the published schema was regenerated and its own test
    /// passed — but `TUNNEL_SPEC_FIELDS` was not updated, so applying the very
    /// `gateway.yaml` the app templates now ship was refused with «unknown
    /// field 'service' in spec». Two lists described one type and nothing
    /// compared them.
    ///
    /// The direction is one-way on purpose: a name in `*_SPEC_FIELDS` with no
    /// property is legitimate (the grouped Container/Vm forms are hoisted
    /// before their struct is deserialized, so they exist in a manifest and not
    /// in the type — see the test below), while a property the accept list does
    /// not know is always a document the engine refuses for no reason.
    #[test]
    fn no_spec_field_is_missing_from_the_list_a_manifest_is_validated_against() {
        let s = manifest_schema(None).expect("the full schema");
        let defs = s["$defs"].as_object().expect("$defs");
        let mut missing: Vec<String> = Vec::new();
        for kind in TYPED_KINDS {
            let mut generator = SchemaSettings::draft2020_12().into_generator();
            let Some((_, def_name, accepted)) = typed_spec_parts(&mut generator, kind) else {
                continue;
            };
            let Some(props) = defs
                .get(def_name)
                .and_then(|d| d.get("properties"))
                .and_then(|p| p.as_object())
            else {
                continue;
            };
            for name in props.keys() {
                if !accepted.contains(&name.as_str()) {
                    missing.push(format!("{kind} ({def_name}): spec.{name}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "field(s) in a spec struct that the manifest validator would refuse as \
             unknown — add them to that Kind's `*_SPEC_FIELDS`:\n  {}",
            missing.join("\n  ")
        );
    }

    /// ...but not at the cost of a FALSE POSITIVE, which would be worse than
    /// the gap. Two shapes reach the same fields and only one is in the struct:
    /// the grouped Container form is hoisted BEFORE `ContainerSpec` is ever
    /// deserialized, so `resources:`/`security:`/`storage:`/`limits:` exist in a
    /// valid manifest and do not exist in the type. Deriving strictness from the
    /// struct alone would flag correct manifests — which is why the accept list
    /// comes from the same `*_SPEC_FIELDS` the engine's own warning uses.
    #[test]
    fn the_grouped_form_and_the_two_shapes_of_env_and_network_stay_valid() {
        let s = manifest_schema(None).unwrap();
        let props = &s["$defs"]["ContainerSpec"]["properties"];
        for group in ["resources", "security", "storage", "limits"] {
            assert!(
                props.get(group).is_some(),
                "the grouped form's `{group}:` would be rejected as unknown"
            );
        }
        // `network` and `env` accept a scalar/array OR a mapping.
        for dual in ["network", "env"] {
            assert!(
                props[dual].get("anyOf").is_some(),
                "`{dual}` only describes one of its two accepted shapes"
            );
        }
    }

    /// `kind: Container` has two valid spec shapes — the flat one and the k8s
    /// Pod shape (`spec.containers[]`). `container::apply` picks between them by
    /// the presence of `spec.containers`, so describing only the flat one would
    /// reject `examples/compute/pod.yaml`, a documented working manifest.
    #[test]
    fn kind_container_accepts_the_flat_and_pod_shapes() {
        let s = manifest_schema(Some("Container")).unwrap();
        let spec = &s["allOf"][0]["then"]["properties"]["spec"];
        let alts = spec["anyOf"].as_array().expect("two shapes expected");
        assert_eq!(alts.len(), 2, "{spec:#?}");
    }

    /// **A typo INSIDE a Stack child is as visible as one in a top-level document.**
    /// The items used to be «anything», so `imgae:` in a container of a Stack
    /// validated clean and showed only at apply. Every group's item spec is now
    /// the SAME schema the Kind has at the top level — not a copy that can
    /// drift — and the items themselves are closed (`nmae:` would otherwise pass).
    #[test]
    fn every_stack_group_is_typed_against_its_kinds_own_spec() {
        let s = manifest_schema(None).unwrap();
        let defs = &s["$defs"];
        let props = &defs["StackSpec"]["properties"];
        assert_eq!(
            defs["StackSpec"]["additionalProperties"],
            serde_json::Value::Bool(false)
        );
        for (group, kind) in super::super::kinds::stack_groups() {
            let item = &props[group]["items"];
            assert_eq!(
                item["additionalProperties"],
                serde_json::Value::Bool(false),
                "{group}: an item with a misspelt `name:` would validate"
            );
            assert!(item["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "name"));
            let top = s["allOf"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["if"]["properties"]["kind"]["const"] == kind)
                .unwrap_or_else(|| panic!("{kind} has no branch"));
            assert_eq!(
                item["properties"]["spec"], top["then"]["properties"]["spec"],
                "{group}: the item spec is not the spec of {kind}"
            );
        }
        // The old spelling takes the same schema.
        assert_eq!(props["tunnels"], props["gateways"]);
    }

    /// `schema print --kind Stack` (and `explain Stack…`) never visits the
    /// children's own branches, so it is the one path where their `$defs` would
    /// come out WITHOUT the strictness — a typo would validate there and not in
    /// the full schema.
    #[test]
    fn the_stack_alone_still_closes_its_children() {
        let s = manifest_schema(Some("Stack")).unwrap();
        let defs = &s["$defs"];
        for (group, kind) in super::super::kinds::stack_groups() {
            let spec = deref(
                defs["StackSpec"]["properties"][group]["items"]["properties"]["spec"].clone(),
                defs,
            );
            if kind == k::CONTAINER {
                continue; // anyOf flat|pod, each closed on its own
            }
            assert_eq!(
                spec["additionalProperties"],
                serde_json::Value::Bool(false),
                "{group} ({kind}) would accept a misspelt field inside a Stack"
            );
        }
    }

    /// The schema published in `docs/schema/v1/delonix.json` is what an editor
    /// actually fetches, so it has to BE the generated one.
    ///
    /// Without this test the published file becomes exactly what this whole ADR
    /// exists to abolish: a second, hand-updated copy of the truth, silently
    /// drifting. Regenerate with:
    ///
    /// ```text
    /// delonix manifest schema > docs/schema/v1/delonix.json
    /// ```
    #[test]
    fn the_published_schema_is_up_to_date_with_the_code() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/schema/v1/delonix.json"
        );
        let published: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(path).expect("docs/schema/v1/delonix.json is missing"),
        )
        .expect("the published schema is not valid JSON");
        let generated = manifest_schema(None).unwrap();
        assert_eq!(
            published, generated,
            "the published schema is stale — regenerate it with \
             `delonix manifest schema > docs/schema/v1/delonix.json`"
        );
    }

    /// Every closed set of the firewall and the perimeter gateway is PUBLISHED
    /// as an `enum`, not merely refused at apply time.
    ///
    /// The engine already refuses each of these by name — `scope: netowrk`,
    /// `defaultPolicy: dney`, `action: alow`, `kind: hots` all fail, each with
    /// its own sentence. What the schema published was `"type": "string"`, so
    /// an editor validating the manifest called the typo fine and the operator
    /// found out from the apply. That is the defect `cluster`'s `cni` paid for
    /// in DX-1701 (`cni: cilum`), and
    /// `the_published_schema_offers_the_same_cni_values_as_the_code` is the
    /// guard that was added for it; these are the same hole in eleven more
    /// fields, all of them on a SECURITY surface — a firewall direction, a
    /// default verdict, a rule's action.
    ///
    /// The table is the test, because there is no reflection for it: a field
    /// whose `#[schemars]` literal is dropped, or whose set gains a value the
    /// doc comment does not name, fails here.
    ///
    /// `null` is in every optional field's set ON PURPOSE. `schemars` emits
    /// `"type": ["string", "null"]` for an `Option`, and a validator requires
    /// `enum` AND `type` to hold together — so an enum without `null` would
    /// make the schema refuse an explicitly empty `scope:`, which the engine
    /// accepts as "absent, take the default". A schema that refuses what the
    /// engine accepts is worse than one that publishes nothing.
    #[test]
    fn the_published_schema_names_every_closed_set_of_the_firewall_and_the_gateway() {
        // (definition, field, the values the field's own doc comment names)
        let table: &[(&str, &str, &[serde_json::Value])] = &[
            (
                "FwDocSpec",
                "direction",
                &[
                    serde_json::json!("ingress"),
                    serde_json::json!("egress"),
                    serde_json::json!(null),
                ],
            ),
            (
                "FwDocSpec",
                "scope",
                &[
                    serde_json::json!("container"),
                    serde_json::json!("network"),
                    serde_json::json!("vm"),
                    serde_json::json!("systemcontainer"),
                    serde_json::json!(null),
                ],
            ),
            (
                "FwDocSpec",
                "defaultPolicy",
                &[
                    serde_json::json!("allow"),
                    serde_json::json!("deny"),
                    serde_json::json!(null),
                ],
            ),
            (
                "FwDocRule",
                "proto",
                &[
                    serde_json::json!("any"),
                    serde_json::json!("tcp"),
                    serde_json::json!("udp"),
                    serde_json::json!("icmp"),
                    serde_json::json!(null),
                ],
            ),
            (
                "FwDocRule",
                "action",
                &[
                    serde_json::json!("allow"),
                    serde_json::json!("deny"),
                    serde_json::json!(null),
                ],
            ),
            (
                "GatewayNatSpec",
                "kind",
                &[serde_json::json!("snat"), serde_json::json!("dnat")],
            ),
            (
                "GatewayNatSpec",
                "protocol",
                &[
                    serde_json::json!("tcp"),
                    serde_json::json!("udp"),
                    serde_json::json!(null),
                ],
            ),
            (
                "GatewayPolicySpec",
                "direction",
                &[serde_json::json!("ingress"), serde_json::json!("egress")],
            ),
            (
                "GatewayPolicySpec",
                "defaultPolicy",
                &[
                    serde_json::json!("allow"),
                    serde_json::json!("deny"),
                    serde_json::json!(null),
                ],
            ),
            (
                "GatewayPolicyRuleSpec",
                "proto",
                &[
                    serde_json::json!("any"),
                    serde_json::json!("tcp"),
                    serde_json::json!("udp"),
                    serde_json::json!(null),
                ],
            ),
            (
                "GatewayPolicyRuleSpec",
                "action",
                &[
                    serde_json::json!("allow"),
                    serde_json::json!("deny"),
                    serde_json::json!(null),
                ],
            ),
            (
                "GatewayAliasSpec",
                "kind",
                &[serde_json::json!("host"), serde_json::json!("network")],
            ),
        ];
        let schema = manifest_schema(None).unwrap();
        for (defn, field, want) in table {
            let got = schema["$defs"][defn]["properties"][field]["enum"]
                .as_array()
                .unwrap_or_else(|| {
                    panic!(
                        "{defn}.{field} publishes no enum — an editor validates a typo on a \
                         security field as fine"
                    )
                });
            assert_eq!(got, &want.to_vec(), "{defn}.{field}");
        }
    }

    /// The node's taint effects, published and kept in step with the constant
    /// that enforces them — not a second copy of the three names.
    #[test]
    fn the_published_schema_offers_the_same_taint_effects_as_the_code() {
        let schema = manifest_schema(None).unwrap();
        let from_schema = schema["$defs"]["TaintSpec"]["properties"]["effect"]["enum"]
            .as_array()
            .expect("TaintSpec.effect has to carry an enum")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            from_schema,
            delonix_model::node_meta::TAINT_EFFECTS.to_vec(),
            "the schema and `node_meta::TAINT_EFFECTS` disagree"
        );
    }

    /// The volume's two closed sets, each against the constant
    /// `check_modes_and_reclaim` refuses by. `accessModes` is a LIST, so the
    /// enum lands on the item: a validator checks each entry, which is what the
    /// engine does too (it refuses the first entry outside the set).
    #[test]
    fn the_published_schema_offers_the_same_volume_sets_as_the_code() {
        let schema = manifest_schema(None).unwrap();
        let modes = schema["$defs"]["VolumeSpec"]["properties"]["accessModes"]["items"]["enum"]
            .as_array()
            .expect("accessModes publishes its enum on the item, not on the array")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(modes, super::super::volume::ACCESS_MODES.to_vec());

        let reclaim = schema["$defs"]["VolumeSpec"]["properties"]["reclaimPolicy"]["enum"]
            .as_array()
            .expect("reclaimPolicy has to carry an enum")
            .clone();
        // `null` is the absent case `reclaim_policy()` reads as `Retain`; the
        // named values are the constant, in its order (the first IS the
        // default, which `RECLAIM_POLICIES[0]` relies on).
        let named = reclaim
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<_>>();
        assert_eq!(named, super::super::volume::RECLAIM_POLICIES.to_vec());
        assert!(
            reclaim.iter().any(serde_json::Value::is_null),
            "an optional field's enum has to carry null, or the schema refuses \
             an explicitly empty `reclaimPolicy:` the engine accepts"
        );
    }

    /// The VM's three closed device sets, each against the constant its
    /// refusal reads. The `bus` and `video` comments named this test before it
    /// existed, so the `enum` in their `#[schemars]` attributes — literals, the
    /// attribute takes no expressions — was kept in step by nothing.
    ///
    /// `bus` and `video` are optional, so their sets carry `null` (the engine
    /// accepts an explicitly empty field and lets the provider pick); a NIC's
    /// `type` is the attachment itself and carries none.
    #[test]
    fn the_published_schema_offers_the_same_extra_device_sets_as_the_code() {
        use super::super::vm::{EXTRA_DISK_BUSES, EXTRA_NIC_KINDS, VM_VIDEO_MODELS};
        let schema = manifest_schema(None).unwrap();
        let set = |defn: &str, field: &str| -> (Vec<String>, bool) {
            let values = schema["$defs"][defn]["properties"][field]["enum"]
                .as_array()
                .unwrap_or_else(|| panic!("{defn}.{field} has to carry an enum"));
            let named = values
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            (named, values.iter().any(serde_json::Value::is_null))
        };
        for (defn, field, want, optional) in [
            ("ExtraDiskSpec", "bus", EXTRA_DISK_BUSES, true),
            ("ExtraNicSpec", "kind", EXTRA_NIC_KINDS, false),
            ("VmSpec", "video", VM_VIDEO_MODELS, true),
        ] {
            let (named, has_null) = set(defn, field);
            assert_eq!(
                named,
                want.to_vec(),
                "{defn}.{field} and its constant disagree"
            );
            assert_eq!(
                has_null, optional,
                "{defn}.{field}: null in the set iff the field is optional"
            );
        }
    }

    /// A value this schema publishes has to be one the engine accepts, or the
    /// schema is a second authority that disagrees with the first. Proved
    /// against the real `scope` refusal, the only one of the eleven reachable
    /// without a store: every published value passes, and a typo on either
    /// side of it does not.
    #[test]
    fn every_scope_the_schema_publishes_is_a_scope_the_engine_knows() {
        let schema = manifest_schema(None).unwrap();
        let published = schema["$defs"]["FwDocSpec"]["properties"]["scope"]["enum"]
            .as_array()
            .expect("scope publishes an enum")
            .clone();
        for v in &published {
            // `null` is the absent case, which the engine reads as `container`.
            let scope = v.as_str().unwrap_or("container");
            assert!(
                matches!(scope, "container" | "network" | "vm" | "systemcontainer"),
                "the schema publishes scope '{scope}', which `apply_fw_doc` refuses"
            );
        }
        for typo in ["netowrk", "containers", "systemContainer", "VM"] {
            assert!(
                !published.iter().any(|v| v.as_str() == Some(typo)),
                "the schema must not publish '{typo}'"
            );
        }
    }

    /// A Kind with two accepted spellings is an `anyOf` in the schema — a
    /// validator handles that, a human reading `explain` does not: the union has
    /// no `properties` of its own, so the answer came back EMPTY and
    /// `explain Container.ports` failed. A regression introduced by this very
    /// work, when `kind: Container` gained the Pod spelling.
    #[test]
    fn explain_walks_an_anyof_by_the_canonical_shape() {
        assert!(explain("Container", None, false).is_ok());
        assert!(explain("Container.ports", None, false).is_ok());
        assert!(explain("Container.image", None, false).is_ok());
    }

    /// Walking into a list only makes sense when there is more path to walk.
    /// Doing it on the LAST segment reported the ITEM type as the field's own
    /// type: `Container.ports` answered `string` for an `array<string>`.
    #[test]
    fn a_list_as_a_leaf_reports_the_list_type() {
        let s = manifest_schema(None).unwrap();
        let defs = &s["$defs"];
        let ports = deref(defs["ContainerSpec"]["properties"]["ports"].clone(), defs);
        assert_eq!(type_of(&ports).unwrap(), "array<string>");
    }
}
