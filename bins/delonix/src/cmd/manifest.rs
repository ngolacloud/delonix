//! `delonix-manifest.yaml` — declarative multi-document manifest, in the
//! Kubernetes style (`apiVersion`/`kind`/`metadata`/`spec`), for the 5 Kinds
//! already covered by a CLI group: `Container`/`Image`/`Vm`/`Volume`/`Network`.
//!
//! **`apply` semantics: "ensure present", not a reconciler.** No
//! continuous diffing/rollout/drift-detection — that is the job of an
//! orchestrator with controllers (out of scope here, deliberately). Each
//! `apply` of a resource checks whether it already exists by name; if so, it skips; if
//! not, it creates it with the same logic as the equivalent `create`/`run`/`pull` command.
//! See `cmd::stack` for the composition of all the Kinds (`stack apply`).

use super::kinds as k;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use delonix_model::{Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Metadata {
    pub name: String,
    /// Logical ISOLATION namespace (default `default`). Resources of different
    /// namespaces do not reach each other (only a `kind: Dependency` breaks through). See the
    /// "namespace isolation" section in AGENTS.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Free labels to group/select resources (k8s style). Optional —
    /// the runtime is single-tenant, there are no namespaces; this is just organization.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Free annotations (notes, prereqs, references) — carried through to the
    /// `describe`. Mostly uninterpreted, with named exceptions the engine acts on:
    /// `delonix.io/ignore-fields` drops the listed fields from the diff (ADR-0088
    /// A5, `reconcile::IGNORE_FIELDS`); the `delonix.io/*` reconcile annotations
    /// (`stack`, `last-applied`) are set by the engine, not the author.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
}

/// A manifest document — `spec` stays raw (`serde_yaml::Value`) until the
/// right Kind's group re-deserializes it into its typed type (`ContainerSpec`,
/// `VmSpec`, ...). Avoids this module having to know the 5 spec types.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestDoc {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    pub kind: String,
    pub metadata: Metadata,
    #[serde(default)]
    pub spec: serde_yaml::Value,
}

/// Renders the docs as YAML with every default materialized (dry-run,
/// `kubectl apply --dry-run=client -o yaml` style). Each doc's spec is
/// round-tripped through its typed struct so the `#[serde(default)]`s appear;
/// Kinds without a typed renderer fall back to the raw spec (still shown). Stacks
/// are already expanded and Kinds canonicalized by `load`, so the output is
/// exactly what WOULD be applied.
pub fn render_with_defaults(docs: &[ManifestDoc]) -> Result<String> {
    let mut out = String::new();
    for (i, doc) in docs.iter().enumerate() {
        if i > 0 {
            out.push_str("---\n");
        }
        let mut d = doc.clone();
        d.spec = filled_spec(doc)?;
        out.push_str(&serde_yaml::to_string(&d).map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf(
                    "dry-run: failed to serialize {kind} '{name}'",
                    &[("kind", &doc.kind), ("name", &doc.metadata.name)],
                )
            ))
        })?);
    }
    Ok(out)
}

/// Round-trips a doc's spec through its typed struct so `#[serde(default)]`s
/// materialize. Kinds not yet wired fall back to the raw spec.
fn filled_spec(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    use crate::cmd;
    match doc.kind.as_str() {
        k::RUNTIME_POLICY => cmd::policy::spec_with_defaults(doc),
        k::NETWORK => cmd::network::spec_with_defaults(doc),
        k::NETWORK_ROUTE => cmd::netroute::spec_with_defaults(doc),
        k::SERVICE => cmd::service::spec_with_defaults(doc),
        k::GITOPS_SOURCE => cmd::gitops::spec_with_defaults(doc),
        k::IPPOOL => cmd::ippool::spec_with_defaults(doc),
        k::IP_ADDRESS => cmd::ipaddress::spec_with_defaults(doc),
        k::SNAPSHOT => cmd::snapshot::spec_with_defaults(doc),
        k::STORAGE_POOL => cmd::storage_pool::spec_with_defaults(doc),
        k::VOLUME => cmd::volume::spec_with_defaults(doc),
        // Secret DOES get a round-trip, and its values are redacted on the way
        // (`secret::spec_with_defaults`). It used to be the one Kind skipped
        // here, which made the most sensitive document in the manifest the only
        // one with no `--dry-run` — the one place you most want to check what
        // was read before applying was the one place you could not.
        k::SECRET => cmd::secret::spec_with_defaults(doc),
        // A Config round-trips too, and its values ARE shown (cleartext).
        k::CONFIG => cmd::config_kind::spec_with_defaults(doc),
        // A Pipeline shows its step order and the `propose.as` default (D4).
        k::PIPELINE => cmd::pipeline::spec_with_defaults(doc),
        k::COMPUTE_PLACEMENT => cmd::compute_placement::spec_with_defaults(doc),
        k::IMAGE => cmd::image::spec_with_defaults(doc),
        k::APP => cmd::app::spec_with_defaults(doc),
        k::VM => cmd::vm::spec_with_defaults(doc),
        k::POD => cmd::pod::spec_with_defaults(doc),
        k::HTTP_ROUTE => cmd::httproute::spec_with_defaults(doc),
        k::INGRESS => cmd::httproute::ingress_spec_with_defaults(doc),
        k::FIREWALL_POLICY => cmd::firewall::spec_with_defaults(doc),
        k::NETWORK_ACCESS_RULE => cmd::network_access_rule::spec_with_defaults(doc),
        k::NETWORK_GATEWAY => cmd::network_gateway::spec_with_defaults(doc),
        k::NETWORK_ZONE => cmd::network_zone::spec_with_defaults(doc),
        k::SYSTEM_CONTAINER => cmd::system_container::spec_with_defaults(doc),
        k::CONTAINER if doc.spec.get("containers").is_some() => {
            cmd::container::pod_spec_with_defaults(doc)
        }
        k::CONTAINER => cmd::container::spec_with_defaults(doc),
        _ => Ok(doc.spec.clone()),
    }
}

/// explicit `-f <file>`, or `./delonix-manifest.yaml` by default.
pub fn resolve_path(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p);
    }
    let default = PathBuf::from("delonix-manifest.yaml");
    if default.exists() {
        Ok(default)
    } else {
        Err(Error::Invalid(
            super::po::t("no manifest: pass -f <file> or create a ./delonix-manifest.yaml").into(),
        ))
    }
}

/// The text of a manifest; `-` is the standard input, read once and kept: one
/// `apply` opens its manifest more than once.
pub(crate) fn read_source(path: &Path) -> std::io::Result<String> {
    static STDIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if path != Path::new("-") {
        return std::fs::read_to_string(path);
    }
    if STDIN.get().is_none() {
        let _ = STDIN.set(std::io::read_to_string(std::io::stdin())?);
    }
    Ok(STDIN.get().cloned().unwrap_or_default())
}

/// The single `apiVersion` every Kind used to share, and which **keeps
/// loading**.
///
/// Not a legacy spelling to be renamed away: `docs/cli-stability.md` promises
/// that `apiVersion: delonix.io/v1` only changes with a `v2`, and that a `v2`
/// does not ship without `v1` still being accepted. ADR-0020 chose to keep that
/// promise — clean cut for COMMANDS, a step down for MANIFESTS. A file in git,
/// reviewed in a PR and pointed at by `$schema` in an editor, does not break
/// because the engine reorganised its groups.
pub(crate) const LEGACY_API_VERSION: &str = "delonix.io/v1";

/// «Is this file a delonix manifest at all», for the guards over `examples/`.
///
/// One function and not a `contains` at each call site, because the three that
/// existed already disagreed. One of them looked for the literal
/// `"apiVersion: delonix.io/"`, which stopped matching the day the examples
/// moved to `apiVersion: compute.delonix.io/v1alpha1` — it then skipped EVERY
/// example, and only a `files >= 20` guard turned that into a failure instead
/// of a vacuously green run over nothing.
///
/// So the question is asked properly: a line that declares an `apiVersion`
/// whose value lives under `delonix.io`. A bare `contains("delonix.io/")` would
/// also match a URL in a comment.
#[cfg(test)]
fn is_delonix_manifest(text: &str) -> bool {
    text.lines().any(|l| {
        l.trim_start()
            .strip_prefix("apiVersion:")
            .is_some_and(|v| v.trim().contains("delonix.io/"))
    })
}

/// Whether this document's `apiVersion` is one this engine serves.
///
/// Two accepted forms, and the newer one is checked **per Kind**: the group is
/// part of the identity, so `apiVersion: storage.delonix.io/v1alpha1` on a
/// `kind: Pod` is a mistake worth catching rather than a spelling to shrug at.
/// That is what Kubernetes does with its own groups, and the reason the version
/// is a column in [`super::kinds`] instead of a shared constant.
///
/// `None` means «not this engine's», and the caller composes the error — it
/// needs the Kind and the name, which this does not have.
fn api_version_accepted(kind: &str, version: &str) -> bool {
    if version == LEGACY_API_VERSION {
        return true;
    }
    super::kinds::all().any(|f| f.kind == kind && f.api_version == version)
}

/// The group collapse of ADR-0086 D1: the nine `v1alpha1` groups fold into the
/// six the catalog is born with at `v1beta1`. Only the groups that MOVED are
/// listed; a group that kept its name maps to itself.
pub(crate) const GROUP_COLLAPSE: &[(&str, &str)] = &[
    ("security", "policy"),
    ("artifact", "core"),
    ("gateway", "networking"),
    ("gitops", "core"),
    ("infrastructure", "cluster"),
];

/// Converts an OLD `apiVersion` to the catalog-v1 canonical (ADR-0086 D5): a
/// `<group>.delonix.io/v1alpha1` becomes `<newgroup>.delonix.io/v1beta1`, the
/// group collapsed per [`GROUP_COLLAPSE`]. `None` for anything that is not an
/// old domain-group `v1alpha1` form — the shared legacy `delonix.io/v1` (which
/// keeps loading untouched, ADR-0020) and an already-`v1beta1` value included,
/// so a converted file is left exactly as it is. Pure; the one place the
/// version conversion lives, shared by the loader's deprecation path and
/// `manifest convert`.
pub(crate) fn convert_api_version(old: &str) -> Option<String> {
    let (group, version) = old.split_once(".delonix.io/")?;
    if version != "v1alpha1" {
        return None;
    }
    // Only the NINE original domain groups convert. A provider group (`proxmox`,
    // ADR-0086 D6) carries its own `v1alpha1` on its own cadence and must NOT be
    // bumped to `v1beta1`; anything else is left as written too.
    const OLD_DOMAIN_GROUPS: &[&str] = &[
        "security",
        "artifact",
        "gitops",
        "gateway",
        "infrastructure",
        "compute",
        "networking",
        "storage",
        "core",
    ];
    if !OLD_DOMAIN_GROUPS.contains(&group) {
        return None;
    }
    let new_group = GROUP_COLLAPSE
        .iter()
        .find(|(o, _)| *o == group)
        .map(|(_, n)| *n)
        .unwrap_or(group);
    Some(format!("{new_group}.delonix.io/v1beta1"))
}

/// [`convert_api_version`] with the one Kind-dependent case (ADR-0086 D6):
/// `SystemContainer` is a PROVIDER-specific Kind, so a `compute` apiVersion of
/// any version converts to the `proxmox` provider group — not to the `compute`
/// domain group the string-only rule would give. Every other Kind is a pure
/// group/version rewrite, so the `kind` is ignored. `None` means «already
/// canonical / nothing to convert», as in the string form.
pub(crate) fn convert_api_version_for(kind: &str, old: &str) -> Option<String> {
    if kind == super::kinds::SYSTEM_CONTAINER {
        let (group, _) = old.split_once(".delonix.io/")?;
        return (group == "compute").then(|| "proxmox.delonix.io/v1alpha1".to_string());
    }
    convert_api_version(old)
}

/// Rewrites a manifest's `apiVersion` lines to the catalog-v1 canonical
/// (ADR-0086 D5), returning the new text and the `(old, new)` changes it made.
/// TEXT-level on purpose: a file people keep in git carries comments and a
/// deliberate layout that a serde round-trip would erase; only the `apiVersion`
/// value changes, every other byte (and every field) is left as written — which
/// is also why `convert` of an already-`v1beta1` file is a no-op. Indentation is
/// preserved; a value already at `v1beta1` or the legacy spelling is untouched.
pub(crate) fn convert_manifest_text(text: &str) -> (String, Vec<(String, String)>) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    // Which document each line belongs to — a line that is a bare `---` starts
    // the next one. Needed because `SystemContainer`'s conversion depends on its
    // Kind (ADR-0086 D6), and the `kind:` line is a sibling of the `apiVersion:`.
    let mut doc_of = vec![0usize; lines.len()];
    let mut doc = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if line.trim_end() == "---" {
            doc += 1;
        }
        doc_of[i] = doc;
    }
    let mut kind_of: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        if let Some(v) = line.trim_start().strip_prefix("kind:") {
            kind_of
                .entry(doc_of[i])
                .or_insert_with(|| canonical_kind(v.trim()).to_string());
        }
    }
    let mut changes = Vec::new();
    let out = lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let (indent, rest) = line.split_at(line.len() - line.trim_start().len());
            let Some(value) = rest.strip_prefix("apiVersion:") else {
                return line.to_string();
            };
            // The trailing newline (if any) rides on `value`; keep it on the new line.
            let newline = if value.ends_with('\n') { "\n" } else { "" };
            let raw = value.trim();
            let kind = kind_of.get(&doc_of[i]).map(String::as_str).unwrap_or("");
            let Some(canonical) = convert_api_version_for(kind, raw) else {
                return line.to_string();
            };
            changes.push((raw.to_string(), canonical.clone()));
            format!("{indent}apiVersion: {canonical}{newline}")
        })
        .collect();
    (out, changes)
}

/// Normalizes the `kind` to its canonical form, accepting common synonyms —
/// the Kind match is by exact string (`of_kind`), so a `VirtualMachine`
/// or `VM` in a manifest has to resolve to the same `Vm` that the rest of the code
/// uses. Returns the canonical form if known, otherwise the `kind` as-is (unknown
/// Kinds are handled downstream, see `cmd::stack::describe`).
/// Every spelling of a Kind the loader accepts, as `(spelling, canonical)`.
///
/// This used to live inside [`canonical_kind`] as a `match` on the lowercased
/// name, which meant the set of accepted spellings existed only as control flow
/// — unreadable from anywhere else. The schema needs exactly this set (a `kind`
/// it does not list is refused), and deriving it by hand would be a second list
/// of Kinds kept next to the first: the drift this repo has already paid for
/// three times. One table, two consumers.
///
/// The spelling is written the way a person types it; matching stays
/// case-insensitive, so `vm`/`VM`/`Vm` all land on the same row.
pub(crate) const KIND_ALIASES: &[(&str, &str)] = &[
    // A RENAME, so the old spelling is an alias and not a deprecation: no
    // warning, nothing to migrate. `docs/cli-stability.md` draws that line — a
    // renamed name stays accepted as an alias — and it is the same treatment
    // `restart`->`restartPolicy` already gets. A MERGE is the other case, and
    // that one warns, because the semantics moved.
    ("Vm", k::VM),
    ("VirtualMachine", k::VM),
    ("FirewallPolicy", k::FIREWALL_POLICY),
    ("NetworkPolicy", k::FIREWALL_POLICY),
    ("Cluster", k::CLUSTER),
    ("KubernetesCluster", k::CLUSTER),
    ("Tunnel", k::GATEWAY),
    ("Gateway", k::GATEWAY),
    // `KnowDepends` is the name the user asked for; `Dependency` is canonical.
    ("KnowDepends", k::DEPENDENCY),
    ("Dependency", k::DEPENDENCY),
    ("Stack", k::STACK),
    ("Pod", k::POD),
    ("Workload", k::WORKLOAD),
    ("Application", k::APPLICATION),
    ("Job", k::JOB),
    // Catalog v1 renames (ADR-0086 D3): the canonical spelling is now `Bucket`/
    // `Router` (the const VALUE), and the old spelling keeps loading as a silent
    // alias — a rename, nothing to migrate (`docs/cli-stability.md`).
    ("ObjectStorage", k::OBJECT_STORAGE),
    ("Bucket", k::OBJECT_STORAGE),
    ("NetworkGateway", k::NETWORK_GATEWAY),
    ("Router", k::NETWORK_GATEWAY),
    // Only the canonical spelling. `Deployment` is deliberately NOT an alias
    // for it: this engine already accepts a Kubernetes `Deployment` verbatim in
    // `kube play`, and one word meaning two things in one CLI is the drift this
    // table exists to prevent.
    ("Environment", k::ENVIRONMENT),
    ("Telemetry", k::TELEMETRY),
];

pub fn canonical_kind(kind: &str) -> &str {
    // Case-insensitive on purpose: `Vm`/`VM`/`vm`/`VirtualMachine` (any casing)
    // all resolve to the canonical spelling — a half-measure (only some casings)
    // would be worse than nothing, leaving a `kind: vm` to be silently ignored
    // by the `stack apply`.
    KIND_ALIASES
        .iter()
        .find(|(spelling, _)| spelling.eq_ignore_ascii_case(kind))
        .map(|(_, canonical)| *canonical)
        .unwrap_or(kind)
}

/// One entry inside a `kind: Stack` group: a name + the resource's own `spec`.
///
/// A grouped `kind: Stack` bundles resources of several Kinds in ONE document
/// (k8s-Service-like: everything for an app in one place). Expanded at load time
/// into the individual docs, which then flow through the normal per-Kind apply,
/// in dependency order. Each child inherits the Stack's namespace unless it sets
/// its own. The Stack doc itself does not survive the load (it becomes its parts).
///
/// **The groups are not written here.** Which keys a Stack accepts, and which
/// Kind each one holds, is the `stack_group` column of the Kind table
/// (`delonix_stack::kinds`); the expansion, the unknown-field warning and the
/// published schema all read it. There used to be a `StackSpec` struct with one
/// field per group, and it had drifted: four Kinds the stack applies could not
/// be put inside one.
///
/// The published schema types every group's items against the Kind's own spec
/// (see `schema::stack_spec_schema`), which is what makes a typo INSIDE a child
/// visible in the editor and not only at apply.
#[derive(Debug, Deserialize)]
pub(crate) struct StackItem {
    name: String,
    #[serde(default)]
    namespace: Option<String>,
    /// The child's `metadata.labels`. A group item used to carry only name,
    /// namespace and spec, which left a Stack unable to hold a `Service`'s
    /// backends: a Service selects by the LABELS on the workloads, and a
    /// container inside a Stack had no way to be given any at the metadata level.
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(default)]
    spec: serde_yaml::Value,
}

/// Top-level field names accepted in a `kind: Stack` `spec`: the groups, and the
/// old spellings of them (unknown-field warning, schema).
pub fn stack_spec_fields() -> &'static [&'static str] {
    static FIELDS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    FIELDS.get_or_init(super::kinds::stack_spec_fields)
}

/// Expands a `kind: Stack` doc into its constituent resource docs, in the order
/// of the Kind table (which is the apply order). Each child inherits the Stack's
/// namespace by default.
fn expand_stack(doc: &ManifestDoc, base: Option<&Path>) -> Result<Vec<ManifestDoc>> {
    let ns = &doc.metadata.namespace;
    // ADR-0011 §4: deliberately NOT derived from the stack name. Doing that
    // would make the reconciler find nothing of its own in the new namespace
    // and create a SECOND copy of the whole stack, leaving the running one
    // orphaned and unmanaged — a safety change whose failure mode is
    // duplicating production is not a safety change. So it warns, and the
    // scaffold (`stack init`) writes a namespace for NEW stacks instead.
    if ns.is_none() {
        super::output::warn(super::po::t(
            "this stack declares no namespace, so its resources land in the shared 'default' — everything else in 'default' can reach them. Set metadata.namespace to isolate it",
        ));
    }
    stack_children(doc, base)
}

/// [`expand_stack`] without its warning: the children of a `kind: Stack`.
/// [`raw_docs`] reads a file that [`load`] has already read and warned about,
/// and saying the same thing twice is noise.
///
/// `base` is the folder of the manifest, which `spec.compose` is read from
/// (ADR-0127 D2); `None` when the text did not come from a file.
fn stack_children(doc: &ManifestDoc, base: Option<&Path>) -> Result<Vec<ManifestDoc>> {
    let ns = &doc.metadata.namespace;
    let mut groups: Vec<(&str, Vec<StackItem>)> = Vec::new();
    for (group, kind) in super::kinds::stack_groups() {
        // The group itself plus any old spelling of it (`tunnels:` for
        // `gateways:`), concatenated: a manifest mid-migration may carry both.
        let mut items: Vec<StackItem> = Vec::new();
        let keys = std::iter::once(group).chain(
            super::kinds::STACK_GROUP_ALIASES
                .iter()
                .filter(|(_, canonical)| *canonical == group)
                .map(|(old, _)| *old),
        );
        for key in keys {
            let Some(v) = doc.spec.get(key).filter(|v| !v.is_null()) else {
                continue;
            };
            let more: Vec<StackItem> = serde_yaml::from_value(v.clone()).map_err(|e| {
                Error::Invalid(format!(
                    "{}: {e}",
                    super::po::tf(
                        "{kind} '{name}': invalid spec — group '{group}'",
                        &[
                            ("kind", &doc.kind),
                            ("name", &doc.metadata.name),
                            ("group", key)
                        ],
                    )
                ))
            })?;
            items.extend(more);
        }
        groups.push((kind, items));
    }
    let mut out = Vec::new();
    for (kind, items) in groups {
        for it in items {
            out.push(ManifestDoc {
                // A child of a `kind: Stack` is synthesised, so it carries the
                // CANONICAL version of its own Kind rather than the parent's:
                // each Kind now lives in its own group, and a `--dry-run` that
                // printed them all under one version would be teaching a
                // spelling the loader accepts only for compatibility.
                api_version: super::kinds::all()
                    .find(|f| f.kind == kind)
                    .map(|f| f.api_version)
                    .unwrap_or(LEGACY_API_VERSION)
                    .to_string(),
                kind: kind.to_string(),
                metadata: Metadata {
                    name: it.name,
                    namespace: it.namespace.or_else(|| ns.clone()),
                    labels: it.labels,
                    annotations: it.annotations,
                },
                spec: it.spec,
            });
        }
    }
    if let Some(compose) = doc.spec.get("compose").filter(|v| !v.is_null()) {
        let name = &doc.metadata.name;
        let Some(rel) = compose.as_str() else {
            return Err(Error::Invalid(super::po::tf(
                "Stack '{name}': spec.compose is the path of a compose file, relative to the manifest",
                &[("name", name)],
            )));
        };
        let Some(base) = base else {
            return Err(Error::Invalid(super::po::tf(
                "Stack '{name}': spec.compose is read from the folder of the manifest, and this one was not read from a file — a `stack rollback` replays the recorded manifest, which does not hold '{file}'",
                &[("name", name), ("file", rel)],
            )));
        };
        out.extend(super::compose::lower_stack_compose(
            name,
            rel,
            base,
            doc.metadata.namespace.as_deref(),
        )?);
    }
    Ok(out)
}

/// Loads ALL the documents (`---`-separated) of a manifest.
/// Whether `metadata.namespace` does anything on this Kind.
///
/// Namespace here is **network isolation** — the `@dlxns_<ns>` accept plus the
/// cross-namespace `ct state new` drop — so it only means something for a workload that
/// holds an address: `Container`, `Pod`, `Vm`. `Workload` lowers to one of those and
/// `Stack` propagates its namespace to the children it expands into, so both carry it.
///
/// `ShareVolume` honors it too, and for the OTHER meaning: there it is a naming scope — two
/// namespaces can hold a share of the same name, each with its own data directory, and
/// `-v <name>` resolves to the one belonging to the workload's namespace
/// (`VolumeStore::resolve_spec_in`). That is the only Kind where namespace scopes a NAME
/// rather than reachability; `Volume`/`Storage`/`Secret` still do not, and `Storage` in
/// particular is deliberately left global because it is the NAS mount itself — node
/// infrastructure, not a tenant object.
///
/// Takes the CANONICAL kind (`canonical_kind` has already run at the call site), so
/// `VirtualMachine`/`VM` never reach here as such.
///
/// The answer is the `namespaced` column of [`crate::cmd::kinds`] — it used to be
/// a `matches!` of its own, one of the several per-Kind lists that had nothing
/// keeping them in agreement.
pub(crate) fn kind_honors_namespace(kind: &str) -> bool {
    crate::cmd::kinds::honors_namespace(kind)
}

/// The accepted `spec` field names of a Kind — the list each group's `apply`
/// used to consult on its own, now in ONE place so every entry point consults
/// the same one.
///
/// BUG THIS CLOSES, measured across all 16 Kinds with an invented field in the
/// spec: `stack validate` warned about 3 of them, `stack plan` about 3, and
/// `stack apply --dry-run` about 6 — while `delonix secret apply -f` on the very
/// same file answered `unknown field 'x' in spec — ignored (check the
/// spelling)`. The guard existed per Kind and was called from each group's
/// `apply`; `stack.rs` never called it once. So the same file was checked or not
/// depending on which command touched it, and the command whose entire job is to
/// answer «is this manifest right?» was the one that answered least.
///
/// `None` for a Kind with no flat list of its own (`Cluster` nests its specs).
pub(crate) fn spec_fields_for(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        k::RUNTIME_POLICY => Some(crate::cmd::policy::RUNTIME_POLICY_SPEC_FIELDS),
        k::CONTAINER => Some(crate::cmd::container::CONTAINER_SPEC_FIELDS),
        // `replicas` sits beside the `PodSpec`, never in it (ADR-0123 D2).
        k::POD => Some(crate::cmd::application::REPLICATED_POD_SPEC_FIELDS),
        k::VM => Some(crate::cmd::vm::VM_SPEC_FIELDS),
        k::VOLUME => Some(crate::cmd::volume::VOLUME_SPEC_FIELDS),
        k::OBJECT_STORAGE => Some(crate::cmd::objectstorage::OBJECT_STORAGE_SPEC_FIELDS),
        k::NETWORK => Some(crate::cmd::network::NETWORK_SPEC_FIELDS),
        k::IMAGE => Some(crate::cmd::image::IMAGE_SPEC_FIELDS),
        k::SECRET => Some(crate::cmd::secret::SECRET_SPEC_FIELDS),
        k::CONFIG => Some(crate::cmd::config_kind::CONFIG_SPEC_FIELDS),
        k::PIPELINE => Some(crate::cmd::pipeline::PIPELINE_SPEC_FIELDS),
        k::TELEMETRY => Some(crate::cmd::telemetry::TELEMETRY_SPEC_FIELDS),
        k::COMPUTE_PLACEMENT => Some(crate::cmd::compute_placement::COMPUTE_PLACEMENT_SPEC_FIELDS),
        k::APP => Some(crate::cmd::app::APP_SPEC_FIELDS),
        k::INGRESS => Some(crate::cmd::httproute::INGRESS_SPEC_FIELDS),
        k::FIREWALL_POLICY => Some(crate::cmd::firewall::FW_SPEC_FIELDS),
        k::NETWORK_ACCESS_RULE => {
            Some(crate::cmd::network_access_rule::NETWORK_ACCESS_RULE_SPEC_FIELDS)
        }
        k::NETWORK_GATEWAY => Some(crate::cmd::network_gateway::NETWORK_GATEWAY_SPEC_FIELDS),
        k::NETWORK_ZONE => Some(crate::cmd::network_zone::NETWORK_ZONE_SPEC_FIELDS),
        k::SYSTEM_CONTAINER => Some(crate::cmd::system_container::SYSTEM_CONTAINER_SPEC_FIELDS),
        k::HTTP_ROUTE => Some(crate::cmd::httproute::HTTP_ROUTE_SPEC_FIELDS),
        k::DEPENDENCY => Some(crate::cmd::dependency::DEPENDENCY_SPEC_FIELDS),
        k::NETWORK_ROUTE => Some(crate::cmd::netroute::NETWORK_ROUTE_SPEC_FIELDS),
        k::SERVICE => Some(crate::cmd::service::SERVICE_SPEC_FIELDS),
        k::GITOPS_SOURCE => Some(crate::cmd::gitops::GITOPS_SOURCE_SPEC_FIELDS),
        k::IPPOOL => Some(crate::cmd::ippool::IPPOOL_SPEC_FIELDS),
        k::IP_ADDRESS => Some(crate::cmd::ipaddress::IP_ADDRESS_SPEC_FIELDS),
        k::SNAPSHOT => Some(crate::cmd::snapshot::SNAPSHOT_SPEC_FIELDS),
        k::STORAGE_POOL => Some(crate::cmd::storage_pool::STORAGE_POOL_SPEC_FIELDS),
        k::GATEWAY => Some(crate::cmd::tunnel::TUNNEL_SPEC_FIELDS),
        k::WORKLOAD => Some(crate::cmd::workload::WORKLOAD_SPEC_FIELDS),
        k::APPLICATION => Some(crate::cmd::application::REPLICATED_POD_SPEC_FIELDS),
        // A Job's spec IS a PodSpec (run-to-completion; the restartPolicy default
        // is applied at lowering, not a new field).
        k::JOB => Some(crate::cmd::container::POD_SPEC_FIELDS),
        k::STACK => Some(stack_spec_fields()),
        k::CLUSTER => Some(crate::cmd::cluster::CLUSTER_SPEC_FIELDS),
        k::ENVIRONMENT => Some(crate::cmd::environment::ENVIRONMENT_SPEC_FIELDS),
        _ => None,
    }
}

/// [`spec_fields_for`], but for a document — because one Kind can be written in
/// two schemas.
///
/// A `kind: Container` whose spec has `containers:` IS the Kubernetes Pod
/// schema, still accepted on the old Kind. Checking it against the Container
/// list would flag `containers`, `initContainers` and the rest as unknown — the
/// guard shouting at a manifest the engine handles perfectly. This is the same
/// choice `container::apply` was already making inline before the guard moved
/// here.
pub(crate) fn spec_fields_for_doc(doc: &ManifestDoc) -> Option<&'static [&'static str]> {
    if doc.kind == k::CONTAINER && doc.spec.get("containers").is_some() {
        return Some(crate::cmd::container::POD_SPEC_FIELDS);
    }
    spec_fields_for(&doc.kind)
}

/// A field a Kind refuses BY NAME, with its own code, is refused here — before
/// the unknown-field check, and for every command that loads a manifest.
///
/// The unknown-field check would otherwise speak first, and say the wrong
/// thing: measured on the E2E battery after manifests became strict, a
/// `SystemContainer` with `unprivileged: false` answered DX-1000 «unknown field
/// 'unprivileged' — check the spelling» instead of DX-1540. The author spelled
/// it right; the engine does not give what it asks.
fn refused_by_name(doc: &ManifestDoc) -> Result<()> {
    if doc.kind == k::SYSTEM_CONTAINER {
        crate::cmd::system_container::reject_privilege(doc)?;
    }
    // A pool's driver, path or device is the administrator's (ADR-0067 D3):
    // DX-1217 naming the field, not «unknown field».
    if doc.kind == k::STORAGE_POOL {
        crate::cmd::storage_pool::refuse_admin_fields(doc)?;
    }
    Ok(())
}

/// Warns about every unknown `spec` key of one document — the top-level ones and
/// the ones nested inside a grouped form.
///
/// Both live here for the same reason: a check that only runs where the spec is
/// DESERIALIZED runs only on `apply`, and `validate` — the command whose whole
/// job is to answer «is this right?» — stays silent. Measured before the move:
/// `resources.memroy` was reported by `apply --dry-run` and not by `validate`,
/// on the very same file.
fn check_unknown_fields(doc: &ManifestDoc) {
    if let Some(fields) = spec_fields_for_doc(doc) {
        warn_unknown_fields(doc, fields);
    }
    check_pod_members(doc);
    check_pod_security_context(doc);
    check_container_security_context(doc);
    check_pod_network_fields(doc);
    check_container_security_group(doc);
    check_reserved_labels(doc);
    check_container_resources(doc);
    if doc.kind == k::VM {
        let legacy = crate::cmd::vm::legacy_provider_spellings(&doc.spec);
        if !legacy.is_empty() {
            super::output::warn(&super::po::tf(
                "{kind} '{name}': {keys} belong under spec.provider (name + the vendor block) — still accepted, move them to the canonical shape",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("keys", &legacy.join(", ")),
                ],
            ));
        }
    }
    if doc.kind == k::VOLUME {
        crate::cmd::volume::warn_unknown_nested(doc);
    }
    if doc.kind == k::OBJECT_STORAGE {
        crate::cmd::objectstorage::warn_unknown_nested(doc);
    }
    if doc.kind == k::IMAGE {
        crate::cmd::image::warn_unknown_nested(doc);
    }
    let nested = match doc.kind.as_str() {
        k::CONTAINER => crate::cmd::container::unknown_group_keys(&doc.spec),
        k::VM => crate::cmd::vm::unknown_group_keys(&doc.spec),
        _ => Vec::new(),
    };
    for key in nested {
        count_unknown_field_warning(doc, &format!("spec.{key}"));
        super::output::warn(&super::po::tf(
            "{kind} '{name}': unknown field '{key}' in spec (check the spelling)",
            &[
                ("kind", &doc.kind),
                ("name", &doc.metadata.name),
                ("key", &key),
            ],
        ));
    }
}

/// The name a document goes by IN A PLAN (its resource key within its Kind).
///
/// The reconciler identifies a resource by `(kind, name)`. A Container or a
/// Service is scoped by namespace — two tenants may each own `db` — so in a
/// namespace other than `default` the plan name is `<namespace>/<name>`, the
/// form `container`/`find` already accept. `default` keeps the bare name, so
/// nothing changes for a node that does not use namespaces. Every place that
/// matches a plan entry back to its document goes through here, so the two
/// cannot disagree.
pub fn plan_name(doc: &ManifestDoc) -> String {
    match doc.kind.as_str() {
        // This list is NOT «every `Namespaced::Always` Kind»: it is every Kind
        // whose `actual()` also scopes. The two sides have to agree, and the
        // membership below is measured against them, not assumed:
        //
        // - `Container`, `Service`, `GitOpsSource`, `Pipeline` — `actual()`
        //   builds its name with `scoped_plan_name`, so the plan name must too.
        // - `VirtualMachine` — `actual()` names it with `vm::vm_ref`, the same
        //   form. The engine keys a VM by `(namespace, name)` since ADR-0086 D7
        //   (which supersedes ADR-0069 Pending #2 for VMs).
        // - `Pod` is `Namespaced::Always` and deliberately NOT here: its
        //   `actual()` yields the bare name on both sides, because the pod
        //   netns (`pod-<name>`) is still one per name on the node. Scoping one
        //   side only is the defect this comment exists to stop.
        //
        // `Pipeline` was missing and `actual()` scoped: measured 2026-12-15, a
        // pipeline in namespace `production` was written to
        // `<root>/pipelines/production.web.json` and then reported by every
        // later `plan` as `+ Pipeline/web` — «to create», forever, because
        // `desired` called it `web` and `actual` called it `production/web`. A
        // `--prune` would have seen the record as an orphan, and the ownership
        // stamp looked up `default/web` and failed.
        k::CONTAINER | k::SERVICE | k::GITOPS_SOURCE | k::PIPELINE | k::VM => scoped_plan_name(
            doc.metadata.namespace.as_deref().unwrap_or_default(),
            &doc.metadata.name,
        ),
        _ => doc.metadata.name.clone(),
    }
}

/// `<namespace>/<name>` outside `default`, the bare name inside it.
pub fn scoped_plan_name(namespace: &str, name: &str) -> String {
    if namespace.is_empty() || namespace.eq_ignore_ascii_case("default") {
        name.to_string()
    } else {
        format!("{namespace}/{name}")
    }
}

/// The inverse of [`scoped_plan_name`]: `(namespace, name)`; the namespace is
/// `default` for a bare name.
pub fn split_plan_name(plan: &str) -> (&str, &str) {
    match plan.split_once('/') {
        Some((ns, name)) => (ns, name),
        None => ("default", plan),
    }
}

/// Keys of the POD-level `spec.securityContext` that this engine does not
/// honour. They are NOT misspellings: they are real Kubernetes keys with no
/// destination here, and `apply` refuses them outright (see
/// `delonix_compute::pod::pod_isolation`).
///
/// This exists because `stack validate` answered `OK` on a spec whose
/// `securityContext.runAsUser: 1000` would be refused at apply — measured. The
/// command whose entire job is to answer «is this manifest right?» must not be
/// the last one to find out, and a struct that is not `deny_unknown_fields`
/// cannot find out at all: serde drops the key before anyone looks.
/// A workload document that writes a label under the engine's own prefix.
///
/// The apply drops those keys (`cmd::pod::user_label_pairs`) because
/// `delonix.io/pod` is how a pod's members are FOUND, and a document that
/// redefined it would hide them from `get pods`, from `rm` and from the
/// reconciler. Dropping and not refusing is what the engine already answers for
/// a reserved key on a Network or a Volume (`reconcile::user_labels_field`), but
/// it must not be a surprise at apply time, so `validate` names the key first.
/// Everything else under `metadata.labels` reaches the containers, which is
/// what a `Service` selects.
/// Resource names under a member's `resources.limits`/`requests` that this
/// engine cannot enforce.
///
/// `apply` refuses them (`delonix_compute::pod::refuse_unknown_resources`), but
/// the validator does not run the mapping, so without this it answered `OK` to
/// the very manifest the apply would reject — and before the refusal existed it
/// answered `OK` to one that was silently truncated. Measured on this branch
/// with `nvidia.com/gpu: 1` under `limits`: `stack validate: OK`, and the
/// dry-run's materialized spec printed `limits: {cpu, memory}` back with the
/// GPU gone.
fn check_container_resources(doc: &ManifestDoc) {
    if doc.kind != k::POD && doc.kind != k::CONTAINER && doc.kind != k::APPLICATION {
        return;
    }
    let Some(serde_yaml::Value::Sequence(members)) = doc.spec.get("containers") else {
        return;
    };
    for c in members {
        let Some(res) = c.get("resources") else {
            continue;
        };
        for block in ["limits", "requests"] {
            let Some(serde_yaml::Value::Mapping(m)) = res.get(block) else {
                continue;
            };
            for key in m.keys().filter_map(|k| k.as_str()) {
                if key == "cpu" || key == "memory" {
                    continue;
                }
                count_unknown_field_warning(doc, &format!("resources.{block}.{key}"));
                super::output::warn(&super::po::tf(
                    "{kind} '{name}': resources.{block} asks for '{key}', which this \
                     engine cannot enforce and `apply` REFUSES — {instead}",
                    &[
                        ("kind", &doc.kind),
                        ("name", &doc.metadata.name),
                        ("block", block),
                        ("key", key),
                        (
                            "instead",
                            delonix_compute::pod::unenforceable_resource_advice(key),
                        ),
                    ],
                ));
            }
        }
    }
}

/// Names the two netns-level network refusals at VALIDATE time, so neither
/// first appears as a failed `apply`.
///
/// Both are enforced for real elsewhere — `networkAlias` with replicas in
/// `application::lower_application`, a burst with no rate in
/// `delonix_compute::pod::PodNetns::read`. This is the warning that gets there
/// first; the enforcement is what makes it true.
fn check_pod_network_fields(doc: &ManifestDoc) {
    if doc.kind != k::POD && doc.kind != k::APPLICATION && doc.kind != k::JOB {
        return;
    }
    // A burst allowance with no rate to burst above it: read, and then nothing
    // to apply it to.
    if doc.spec.get("netBurst").is_some() && doc.spec.get("netBps").is_none() {
        super::output::warn(&super::po::tf(
            "{kind} '{name}': spec.netBurst with no spec.netBps does nothing and `apply` \
             REFUSES it — a burst is an allowance ABOVE a rate, so give the rate too \
             (`netBps: 10mbit`) or drop the burst",
            &[("kind", &doc.kind), ("name", &doc.metadata.name)],
        ));
    }
    // An alias shared by N replicas resolves to exactly one of them, silently.
    let replicas = doc
        .spec
        .get("replicas")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    let has_alias = matches!(
        doc.spec.get("networkAlias"),
        Some(serde_yaml::Value::Sequence(s)) if !s.is_empty()
    );
    if replicas > 1 && has_alias {
        super::output::warn(&super::po::tf(
            "{kind} '{name}': spec.networkAlias with replicas {n} is REFUSED by `apply` — an \
             alias resolves to ONE replica's address, not to all {n}, so the name would not \
             balance; use a `kind: Service` with `selector.matchLabels`",
            &[
                ("kind", &doc.kind),
                ("name", &doc.metadata.name),
                ("n", &replicas.to_string()),
            ],
        ));
    }
}

/// Names the per-container refusals of the security group at VALIDATE time.
///
/// Needed because NEITHER Kind runs the mapping during `validate`: measured on
/// a `kind: Pod` and on a k8s-shaped `kind: Container`, both answered
/// `stack validate: OK` with an `envFile` and with two opposite
/// `securityOpt`/`securityContext` lines. The enforcement lives in
/// `container_to_run_opts`; without this the author would first learn of it
/// from a failed `apply`.
fn check_container_security_group(doc: &ManifestDoc) {
    if doc.kind != k::POD && doc.kind != k::CONTAINER && doc.kind != k::APPLICATION {
        return;
    }
    let Some(serde_yaml::Value::Sequence(items)) = doc.spec.get("containers") else {
        return;
    };
    for (i, item) in items.iter().enumerate() {
        if item.get("envFile").is_some() {
            super::output::warn(&super::po::tf(
                "{kind} '{name}': spec.containers[{i}].envFile is REFUSED by `apply` — it reads \
                 a path on the applying node's filesystem, so the same manifest would apply on \
                 one node and fail on another with no Kind declaring the dependency. Put the \
                 variables in a `kind: Secret` or `kind: Config` and name it in `envFrom`",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("i", &i.to_string()),
                ],
            ));
        }
        let sc = item.get("securityContext");
        // `Localhost` would read the profile from the applying node too, and a
        // syscall filter is the last thing that should differ per node in
        // silence.
        if let Some(t) = sc
            .and_then(|v| v.get("seccompProfile"))
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str())
        {
            if t == "Localhost" {
                super::output::warn(&super::po::tf(
                    "{kind} '{name}': spec.containers[{i}].securityContext.seccompProfile.type \
                     'Localhost' is REFUSED by `apply` — the profile would come from the applying \
                     node's filesystem. Use 'RuntimeDefault' or 'Unconfined'",
                    &[
                        ("kind", &doc.kind),
                        ("name", &doc.metadata.name),
                        ("i", &i.to_string()),
                    ],
                ));
            }
        }
        // Both shapes may be written. Only a DISAGREEMENT is refused, so this
        // works out the same two values the mapping does instead of warning on
        // the mere presence of both: writing `securityOpt: [no-new-privileges]`
        // beside `allowPrivilegeEscalation: false` is one statement made twice,
        // and a warning there would be noise on a manifest that applies.
        let written_nnp = item
            .get("securityOpt")
            .and_then(|v| v.as_sequence())
            .and_then(|seq| {
                seq.iter().filter_map(|v| v.as_str()).find_map(|o| {
                    match o.split_once('=') {
                        Some(("no-new-privileges", v)) => Some(v == "true" || v == "1"),
                        // A bare flag is the engine's `=true` (see `app::run`).
                        None if o == "no-new-privileges" => Some(true),
                        _ => None,
                    }
                })
            });
        let derived_nnp = sc
            .and_then(|v| v.get("allowPrivilegeEscalation"))
            .and_then(|v| v.as_bool())
            .map(|allow| !allow);
        if let (Some(w), Some(d)) = (written_nnp, derived_nnp) {
            if w != d {
                super::output::warn(&super::po::tf(
                    "{kind} '{name}': spec.containers[{i}] asks for no-new-privileges={w} in \
                     securityOpt and for the opposite in \
                     securityContext.allowPrivilegeEscalation (the two are INVERTED of each \
                     other) — `apply` REFUSES this. Write one or the other",
                    &[
                        ("kind", &doc.kind),
                        ("name", &doc.metadata.name),
                        ("i", &i.to_string()),
                        ("w", &w.to_string()),
                    ],
                ));
            }
        }
    }
}

fn check_reserved_labels(doc: &ManifestDoc) {
    if doc.kind != k::POD && doc.kind != k::APPLICATION && doc.kind != k::JOB {
        return;
    }
    for key in doc
        .metadata
        .labels
        .keys()
        .filter(|k| k.starts_with(delonix_stack::reconcile::RESERVED_LABEL_PREFIX))
    {
        super::output::warn(&super::po::tf(
            "{kind} '{name}': metadata.labels '{key}' is reserved for the engine and \
             is dropped by `apply` — the '{prefix}' labels are how a pod's members \
             are found; every other label is set on them, and that is what a \
             Service selects",
            &[
                ("kind", &doc.kind),
                ("name", &doc.metadata.name),
                ("key", key),
                ("prefix", delonix_stack::reconcile::RESERVED_LABEL_PREFIX),
            ],
        ));
    }
}

fn check_pod_security_context(doc: &ManifestDoc) {
    if doc.kind != k::POD && doc.kind != k::CONTAINER {
        return;
    }
    let Some(serde_yaml::Value::Mapping(m)) = doc.spec.get("securityContext") else {
        return;
    };
    for key in m.keys().filter_map(|k| k.as_str()) {
        if key == "sysctls" {
            continue;
        }
        count_unknown_field_warning(doc, &format!("spec.securityContext.{key}"));
        super::output::warn(&super::po::tf(
            "{kind} '{name}': spec.securityContext.{key} is not honoured by this \
             engine and `apply` REFUSES it — only `sysctls` has a \
             destination at pod level; `privileged`, `runAsUser` and the \
             capabilities go on the container's own `securityContext`",
            &[
                ("kind", &doc.kind),
                ("name", &doc.metadata.name),
                ("key", key),
            ],
        ));
    }
}

/// Keys of a CONTAINER's `securityContext` that this engine does not honour.
/// The same silent drop as the pod-level one, one level deeper: the validator
/// walks `spec.containers[]` keys but never into them, so a
/// `securityContext.seccompProfile` on a member was swallowed by serde with
/// nothing printed.
///
/// The list is no longer written here. It used to be a hand-made copy, and a
/// copy is how this warning came to claim that `allowPrivilegeEscalation` «is
/// not honoured by this engine» AFTER the mapping existed — a sentence that
/// makes a hardened manifest read as an unhardened one. It now comes from the
/// struct that does the honouring.
fn check_container_security_context(doc: &ManifestDoc) {
    const HONOURED: &[&str] = delonix_compute::pod::POD_SECURITY_CONTEXT_FIELDS;
    if doc.kind != k::POD && doc.kind != k::CONTAINER {
        return;
    }
    let Some(serde_yaml::Value::Sequence(items)) = doc.spec.get("containers") else {
        return;
    };
    for (i, item) in items.iter().enumerate() {
        let Some(serde_yaml::Value::Mapping(sc)) = item.get("securityContext") else {
            continue;
        };
        for key in sc.keys().filter_map(|k| k.as_str()) {
            if HONOURED.contains(&key) {
                continue;
            }
            count_unknown_field_warning(
                doc,
                &format!("spec.containers[{i}].securityContext.{key}"),
            );
            super::output::warn(&super::po::tf(
                "{kind} '{name}': spec.containers[{i}].securityContext.{key} is not honoured by \
                 this engine and is IGNORED — the keys that work here are {honoured}",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("key", key),
                    ("i", &i.to_string()),
                    ("honoured", &HONOURED.join(", ")),
                ],
            ));
        }
    }
}

/// Unknown keys inside each `containers[]` item of a Pod-shaped spec. The
/// top-level check never looked here, so `readinessProbe:` on a member was
/// dropped without a word and the pod was reported ready when it was merely running.
/// (`readinessProbe` is a field since ADR-0127; `livenessProbe` is still not.)
fn check_pod_members(doc: &ManifestDoc) {
    if doc.kind != k::POD && doc.kind != k::CONTAINER {
        return;
    }
    // `initContainers` entries are containers too (ADR-0123 D2): the same
    // fields, the same check.
    for group in ["containers", "initContainers"] {
        let Some(serde_yaml::Value::Sequence(items)) = doc.spec.get(group) else {
            continue;
        };
        for (i, item) in items.iter().enumerate() {
            let serde_yaml::Value::Mapping(m) = item else {
                continue;
            };
            for key in m.keys().filter_map(|k| k.as_str()) {
                if super::container::POD_CONTAINER_FIELDS.contains(&key) {
                    continue;
                }
                count_unknown_field_warning(doc, &format!("spec.{group}[{i}].{key}"));
                // «Check the spelling» is the wrong advice for a POD-level field
                // written one level too deep: the spelling is this engine's own, so
                // the reader goes looking for a typo that is not there. Measured on
                // a pod with `containers[0].networkAlias`, which answered exactly
                // that. Say which level it belongs to instead.
                if delonix_compute::pod::POD_SPEC_FIELDS.contains(&key) {
                    super::output::warn(&super::po::tf(
                        "{kind} '{name}': '{key}' in spec.{group}[{i}] is a POD-level field, \
                     not a per-container one, and is IGNORED here — move it up to `spec`",
                        &[
                            ("kind", &doc.kind),
                            ("name", &doc.metadata.name),
                            ("key", key),
                            ("group", group),
                            ("i", &i.to_string()),
                        ],
                    ));
                    continue;
                }
                super::output::warn(&super::po::tf(
                "{kind} '{name}': unknown field '{key}' in spec.{group}[{i}] (check the spelling)",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("key", key),
                    ("group", group),
                    ("i", &i.to_string()),
                ],
            ));
            }
        }
    }
}

/// Loads a manifest and REFUSES it when any field was not understood.
///
/// A typo (`memroy:`), a field of a newer schema or a field this engine does not
/// implement used to be a warning on stderr and exit 0, so a deployment could run
/// with defaults the author never chose. Every command that applies, plans or
/// diffs a manifest arrives here, so the refusal happens before any effect.
/// `DELONIX_MANIFEST_LENIENT=1` restores the old behaviour for a manifest written
/// for a newer binary; `stack validate` uses [`load_lenient`] so it can report.
///
/// The refusal NAMES the fields. It used to say «listed above», and above it
/// each field's warning said «— ignored»: two lines that contradicted each
/// other, among the other warnings of the same load, with the cause left for
/// the reader to pick out.
pub fn load(path: &Path) -> Result<Vec<ManifestDoc>> {
    let before = thread_unknown_len();
    let docs = load_lenient(path)?;
    let path = path.display().to_string();
    super::plugin::refuse(&docs, &path)?;
    refuse_unknown_since(before, &path)?;
    Ok(docs)
}

/// The same check over the pod spec `kube play` read out of a Kubernetes file:
/// it is the same `PodSpec`, and what this engine does not do was dropped there
/// without a word (#1779).
pub(crate) fn check_played_pod(name: &str, spec: &serde_yaml::Value, path: &str) -> Result<()> {
    let before = thread_unknown_len();
    check_unknown_fields(&ManifestDoc {
        api_version: "v1".into(),
        kind: k::POD.into(),
        metadata: Metadata {
            name: name.into(),
            namespace: None,
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
        },
        spec: spec.clone(),
    });
    refuse_unknown_since(before, path)
}

fn refuse_unknown_since(before: usize, path: &str) -> Result<()> {
    let unknown = take_thread_unknown_from(before);
    if unknown.is_empty() {
        return Ok(());
    }
    let n = unknown.len().to_string();
    let fields = unknown.join(", ");
    if !manifest_lenient() {
        return Err(Error::Invalid(super::po::tf(
            "{path}: nothing was applied — {n} field(s) not understood: {fields}; fix the spelling, or set DELONIX_MANIFEST_LENIENT=1 to apply without them",
            &[("path", path), ("n", &n), ("fields", &fields)],
        )));
    }
    super::output::warn(&super::po::tf(
        "{path}: {n} field(s) not understood, ignored (DELONIX_MANIFEST_LENIENT=1): {fields}",
        &[("path", path), ("n", &n), ("fields", &fields)],
    ));
    Ok(())
}

/// The two levels serde drops in silence: the top of a document and its
/// `metadata`.
///
/// Every Kind's own group checks `spec`, because it knows its fields; nobody
/// checked these. `Metadata` carries no capture for extras and neither does
/// `ManifestDoc`, so `labells:` under `metadata` deserialized clean, validated
/// clean, and applied as *no labels at all* -- and `--strict`, whose whole
/// promise is to refuse an ignored field, said `OK` with exit 0. The same typo
/// one level down, in `spec`, was refused.
///
/// `raw` is the same document as `doc`, as YAML: `doc` is what serde kept, and
/// the difference between them is what this reports.
///
/// Called only for a document that DESERIALIZED. An unknown field is a property
/// of a document the engine understood; one it could not read is reported by the
/// deserialization itself, with the line and column serde gives it. Running this
/// first instead cost 600x on the loader's fuzz campaign: every mutated input
/// that was never going to load printed warnings on the way to being rejected.
///
/// Measured against the published examples: 49 files, 163 manifest documents,
/// every one using exactly these four top-level keys and these four `metadata`
/// keys, so nothing here flags what the engine already accepts.
fn warn_unknown_document_fields(raw: &serde_yaml::Value, doc: &ManifestDoc) {
    const TOP: &[&str] = &["apiVersion", "kind", "metadata", "spec"];
    const META: &[&str] = &["name", "namespace", "labels", "annotations"];
    let Some(map) = raw.as_mapping() else {
        return;
    };
    let (kind, name) = (doc.kind.as_str(), doc.metadata.name.as_str());
    for key in map.keys().filter_map(serde_yaml::Value::as_str) {
        if !TOP.contains(&key) {
            count_unknown_at(kind, name, &format!("{key} (top level)"));
            super::output::warn(&super::po::tf(
                "{kind} '{name}': unknown field '{key}' at the top of the document (check the spelling)",
                &[("kind", kind), ("name", name), ("key", key)],
            ));
        }
    }
    if let Some(meta) = map.get("metadata").and_then(serde_yaml::Value::as_mapping) {
        for key in meta.keys().filter_map(serde_yaml::Value::as_str) {
            if !META.contains(&key) {
                count_unknown_at(kind, name, &format!("metadata.{key}"));
                super::output::warn(&super::po::tf(
                    "{kind} '{name}': unknown field '{key}' in metadata (check the spelling)",
                    &[("kind", kind), ("name", name), ("key", key)],
                ));
            }
        }
    }
}

pub(crate) fn manifest_lenient() -> bool {
    std::env::var("DELONIX_MANIFEST_LENIENT").is_ok_and(|v| v == "1")
}

thread_local! {
    static THREAD_UNKNOWN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The documents as WRITTEN: canonical Kinds, the removed Kinds folded into
/// their successors, a `kind: Stack` expanded into its children — and nothing
/// lowered.
///
/// [`load`] reduces an `Application` to its Pod instances and a `Job` to a Pod
/// with a restart policy, which is right for an apply and loses exactly what
/// `manifest convert --to k8s` translates (`replicas`; that it is a Job). This
/// does not validate: call [`load`] on the same file first.
pub(crate) fn raw_docs(text: &str, label: &str, base: Option<&Path>) -> Result<Vec<ManifestDoc>> {
    let mut docs = Vec::new();
    for de in serde_yaml::Deserializer::from_str(text) {
        let mut doc = ManifestDoc::deserialize(de).map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf("invalid manifest in {path}", &[("path", label)],)
            ))
        })?;
        let canon = canonical_kind(&doc.kind);
        if canon != doc.kind {
            doc.kind = canon.to_string();
        }
        lower_legacy_kind(&mut doc)?;
        if doc.kind == k::STACK {
            for mut child in stack_children(&doc, base)? {
                lower_legacy_kind(&mut child)?;
                docs.push(child);
            }
        } else {
            docs.push(doc);
        }
    }
    Ok(docs)
}

/// Every unknown field this thread has counted, in order. Clones, so the
/// hot paths use the two below instead -- which is why only the tests call
/// this one, and why it is `cfg(test)`: in a release build it is dead code.
#[cfg(test)]
fn thread_unknown_fields() -> Vec<String> {
    THREAD_UNKNOWN.with(|c| c.borrow().clone())
}

/// How many this thread has counted, without copying any of them.
fn thread_unknown_len() -> usize {
    THREAD_UNKNOWN.with(|c| c.borrow().len())
}

/// Takes out the fields counted since `from`, leaving the earlier ones.
///
/// `thread_unknown_fields().split_off(n)` split off a CLONE and dropped it, so
/// the list only ever grew: each `load` then copied every entry of every load
/// before it, twice. A fuzz campaign over the loader made that quadratic.
fn take_thread_unknown_from(from: usize) -> Vec<String> {
    THREAD_UNKNOWN.with(|c| {
        let mut v = c.borrow_mut();
        if from >= v.len() {
            Vec::new()
        } else {
            v.split_off(from)
        }
    })
}

/// [`load`] without the refusals: unknown fields are warned about and counted,
/// and a valid document of a plugin's Kind is returned. For the commands that
/// JUDGE a manifest and change nothing.
pub fn load_lenient(path: &Path) -> Result<Vec<ManifestDoc>> {
    let text = read_source(path).map_err(|e| {
        Error::Invalid(format!(
            "{} {}: {e}",
            super::po::t("could not read"),
            path.display()
        ))
    })?;
    let base = path.parent().map(|p| {
        if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        }
    });
    parse_docs(&text, &path.display().to_string(), base)
}

/// The same load, from text already in hand.
///
/// `label` is what an error message calls the source — a path for a file, and
/// for `stack rollback` the revision it came from. It exists because a revision
/// is replayed from the record and never from disk (ADR-0019): writing it to a
/// temporary file first would work, and would then resolve every relative path
/// in it against the WRONG directory.
pub fn load_str(text: &str, label: &str) -> Result<Vec<ManifestDoc>> {
    load_str_in(text, label, None)
}

/// [`load_str`] for text read from a file in `base`: a `kind: Stack` there
/// may name a compose file next to it (`spec.compose`, ADR-0127 D2).
pub(crate) fn load_str_in(
    text: &str,
    label: &str,
    base: Option<&Path>,
) -> Result<Vec<ManifestDoc>> {
    let docs = parse_docs(text, label, base)?;
    super::plugin::refuse(&docs, label)?;
    Ok(docs)
}

/// The loader itself. It returns the documents of a plugin's Kind too, checked
/// against their schema: every caller but [`load_lenient`] refuses them next.
fn parse_docs(text: &str, label: &str, base: Option<&Path>) -> Result<Vec<ManifestDoc>> {
    if text.trim().is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "{path} is empty (no YAML documents)",
            &[("path", label)],
        )));
    }
    // The same documents as YAML, read in lockstep with the loop below: two
    // iterators over one string yield in the same order, and `Value` accepts
    // everything `ManifestDoc` does, so the pair always lines up. Lazy, so a
    // document is parsed a second time only when the first parse succeeded.
    let mut raws =
        serde_yaml::Deserializer::from_str(text).map(|de| serde_yaml::Value::deserialize(de).ok());
    let mut docs = Vec::new();
    // `kind: Application` documents met on the way in, announced once at the end.
    let mut applications = 0usize;
    // `kind: Workload` documents, the same (ADR-0123 D1) — apart from the
    // `workloads:` entries of a Stack, which `manifest convert` does not reach.
    let mut workloads = 0usize;
    let mut workload_entries = 0usize;
    let mut application_entries = 0usize;
    for de in serde_yaml::Deserializer::from_str(text) {
        let raw = raws.next().flatten();
        let mut doc = ManifestDoc::deserialize(de).map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf("invalid manifest in {path}", &[("path", label)],)
            ))
        })?;
        if let Some(raw) = &raw {
            warn_unknown_document_fields(raw, &doc);
        }
        // Outside `delonix.io`, a Kind can only come from a plugin (ADR-0159).
        // An engine Kind under such a group (`networking.k8s.io/v1` Ingress) goes
        // on, to the message that names the apiVersion it needs.
        if super::plugin::is_foreign(&doc) && !kind_is_known(&doc.kind) {
            super::plugin::check_document(&super::util::state_root(), &doc)?;
            docs.push(doc);
            continue;
        }
        // Canonicalize early: everything else (of_kind, stack::KINDS, describe) speaks
        // only the canonical form, and a `kind: VirtualMachine` becomes a `Vm`.
        let canon = canonical_kind(&doc.kind);
        if canon != doc.kind {
            doc.kind = canon.to_string();
        }
        lower_legacy_kind(&mut doc)?;
        // Catalog v1 (ADR-0086 D5): an old `v1alpha1` group loads, CONVERTED to
        // the `v1beta1` canonical, with one release of warning. The convert is a
        // group/version rewrite only — the specs are unchanged in this phase — so
        // the document goes on exactly as its v1beta1 equivalent would. A file
        // keeps working; `manifest convert` rewrites it so the warning stops.
        if let Some(canonical) = convert_api_version_for(&doc.kind, &doc.api_version) {
            eprintln!(
                "{}",
                super::po::tf(
                    "WARNING: {kind} '{name}': apiVersion '{old}' is deprecated — loading it as '{new}' (run `delonix manifest convert` to update the file)",
                    &[
                        ("kind", &doc.kind),
                        ("name", &doc.metadata.name),
                        ("old", &doc.api_version),
                        ("new", &canonical),
                    ],
                )
            );
            doc.api_version = canonical;
        }
        if !api_version_accepted(&doc.kind, &doc.api_version) {
            // Names BOTH accepted forms. Saying only «delonix.io/v1 is
            // supported» would send someone who wrote a slightly-wrong group
            // back to the old spelling instead of to the right one.
            //
            // Two templates and not one with a pre-built «'A' or 'B'» string:
            // the connector belongs to the SENTENCE, and interpolating an
            // English «or» into a translated message leaves «esperava 'A' or
            // 'B'» — measured, not hypothetical. A placeholder carries a value,
            // never a piece of grammar.
            let group = super::kinds::all()
                .find(|f| f.kind == doc.kind)
                .map(|f| f.api_version);
            let msg = match group {
                Some(g) => super::po::tf(
                    "{kind} '{name}': unknown apiVersion '{version}' (expected '{group}' or '{legacy}')",
                    &[
                        ("kind", &doc.kind),
                        ("name", &doc.metadata.name),
                        ("version", &doc.api_version),
                        ("group", g),
                        ("legacy", LEGACY_API_VERSION),
                    ],
                ),
                None => super::po::tf(
                    "{kind} '{name}': unknown apiVersion '{version}' (expected '{legacy}')",
                    &[
                        ("kind", &doc.kind),
                        ("name", &doc.metadata.name),
                        ("version", &doc.api_version),
                        ("legacy", LEGACY_API_VERSION),
                    ],
                ),
            };
            return Err(Error::Invalid(msg));
        }
        // `metadata.namespace` was accepted on EVERY Kind and honored by three
        // (`docs/discovery/46_GAPS_ENCONTRADOS.md` §5). On the rest it parsed and went
        // nowhere — and "accepted and ignored" on an ISOLATION field reads as "isolated"
        // to whoever wrote it, which is the worst way for a boundary to fail.
        //
        // Warned HERE, before the Stack expansion, on purpose: a namespaced Stack
        // propagates its namespace to every child it expands into, so warning afterwards
        // would fire once per child for a field the user never wrote on that child. Only
        // a namespace written on the document itself is worth a word.
        //
        // The list of Kinds comes from the TABLE and is not spelled out here.
        // It used to be, and it had drifted to three of seven — a warning about
        // namespaces telling someone that `Stack` has none.
        if doc.metadata.namespace.is_some() && !kind_honors_namespace(&doc.kind) {
            super::output::warn(&super::po::tf(
                "{kind} '{name}': metadata.namespace has no effect — it is honored by \
                 {kinds} (it scopes network isolation, not naming)",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("kinds", &crate::cmd::kinds::namespaced_kinds().join(", ")),
                ],
            ));
        }
        // A grouped `kind: Stack` expands into its constituent resource docs
        // (which then flow through the normal per-Kind apply). The Stack doc
        // itself does not survive — it becomes its parts.
        // The guard runs on the document AS WRITTEN, here, because two Kinds do
        // not survive this loop: a `Workload` lowers to a synthetic
        // `Container`/`Vm` and a `Stack` becomes its children. Checking at the
        // end (which is where this first landed) meant those two — and
        // `Dependency`, lowered further down — were the only Kinds to LOSE the
        // warning they already had. Measured: `Dependency` and `Workload` warned
        // before the move and went silent after it.
        refused_by_name(&doc)?;
        check_unknown_fields(&doc);
        if doc.kind == k::STACK {
            // A Stack's children are built HERE, so they never passed through the
            // loop's own lowering. Lower each child on its way out. (The groups
            // that fed the removed Kinds — `storage:`, `shareVolumes:`, `egress:` —
            // are gone from `StackSpec`, so no child carries a removed Kind.)
            for mut child in expand_stack(&doc, base)? {
                lower_legacy_kind(&mut child)?;
                // The child's spec is the user's own text, moved from inside the
                // Stack — a typo there is as invisible as anywhere else. Checked
                // BEFORE a `Workload` child is lowered, for the same reason the
                // top-level guard runs on the document as written.
                refused_by_name(&child)?;
                check_unknown_fields(&child);
                if child.kind == k::APPLICATION {
                    // An `applications:` group lowers to its Pod instances here,
                    // the same 1:N reduction the top-level loop applies — a Stack
                    // child never passes through that loop.
                    application_entries += 1;
                    docs.extend(crate::cmd::application::lower_application(&child)?);
                    continue;
                }
                if child.kind == k::POD {
                    // Same: `replicas` and the `Always` default (ADR-0123 D2).
                    docs.extend(crate::cmd::application::lower_pod(&child)?);
                    continue;
                }
                if child.kind == k::WORKLOAD {
                    // Same reduction the top-level loop applies below: a Stack's
                    // children never pass through it, so a `workloads:` group
                    // would otherwise leave a document no handler claims.
                    workload_entries += 1;
                    child = crate::cmd::workload::lower_workload(&child)?;
                } else if child.kind == k::JOB {
                    child = crate::cmd::job::lower_job(&child)?;
                }
                docs.push(child);
            }
        } else if doc.kind == k::WORKLOAD {
            // A `kind: Workload` lowers to a synthetic `kind: Container`/`kind: VirtualMachine`
            // doc (ADR-0001), which then flows through the normal per-Kind apply —
            // exactly like a Stack child. The Workload doc does not survive.
            workloads += 1;
            docs.push(crate::cmd::workload::lower_workload(&doc)?);
        } else if doc.kind == k::APPLICATION {
            // A `kind: Application` is deprecated (ADR-0123): it lowers to its
            // `replicas` `kind: Pod` INSTANCES, each flowing through the normal
            // Pod apply. The Application doc does not survive.
            applications += 1;
            docs.extend(crate::cmd::application::lower_application(&doc)?);
        } else if doc.kind == k::POD {
            // A written `kind: Pod`: `restartPolicy` defaults to `Always`, and
            // `replicas: N` becomes N instances (ADR-0123 D2).
            docs.extend(crate::cmd::application::lower_pod(&doc)?);
        } else if doc.kind == k::JOB {
            // A `kind: Job` lowers to one `kind: Pod` with `restartPolicy`
            // defaulted to `OnFailure` (ADR-0086 D3) — run-to-completion with retry.
            docs.push(crate::cmd::job::lower_job(&doc)?);
        } else {
            docs.push(doc);
        }
    }
    if docs.is_empty() {
        // NOT the same failure as an empty file, and saying so matters: here the
        // file HAD documents and every one of them dissolved — a `kind: Stack`
        // whose groups were all misspelt expands to nothing, and so does a file
        // of Kinds that only lower into others.
        //
        // Measured 2026-09-10: a Stack with `contaienrs:` (one letter out)
        // warned correctly — "unknown field 'contaienrs' in spec — ignored" —
        // and then failed with «<path> is empty (no YAML documents)», about a
        // file the user can see is not empty. The line that named the real cause
        // scrolled past above; the one that stopped the command pointed at the
        // wrong thing.
        return Err(Error::Invalid(super::po::tf(
            "{path}: every document expanded to nothing — no resource left to apply (a misspelt `kind: Stack` group does this; see the warnings above)",
            &[("path", label)],
        )));
    }
    // `kind: Dependency` lowers to `kind: NetworkPolicy`, LAST and over the whole
    // list — unlike the per-document lowerings above, it has to see every
    // Dependency at once, because several pointing at the same target accumulate
    // into ONE policy (see `dependency::lower_dependencies`). Doing it per
    // document would silently drop every peer but the last.
    let lowered = crate::cmd::dependency::lower_dependencies(&docs)?;
    if !lowered.is_empty() {
        docs.retain(|d| d.kind != k::DEPENDENCY);
        docs.extend(lowered);
    }
    // `VirtualMachine.spec.expose` lowers to a synthetic `kind: HTTPRoute` (ADR-0046).
    let docs = crate::cmd::vm_expose::lower_vm_expose(docs)?;
    // `Network.spec.provider` (a provider-realized segment) folds into the zone's own document (ADR-0070).
    let mut docs = crate::cmd::network_provider::lower_network_providers(docs)?;
    // `Gateway.spec.provider: { type, spec }` normalizes to the scalar + flat fields (ADR-0071).
    crate::cmd::tunnel::lower_tunnel_provider(&mut docs)?;
    // `SystemContainer.spec.provider: { type, spec }` likewise.
    crate::cmd::system_container::lower_system_container_provider(&mut docs)?;
    // `NetworkGateway.spec.provider: { type }` likewise.
    crate::cmd::network_gateway::lower_network_gateway_provider(&mut docs)?;
    // The unknown-field guard, for EVERY document and therefore for every
    // command that reads a manifest — `validate`, `plan`, `apply`, and each
    // group's own `apply`, which all arrive here. See `spec_fields_for` for what
    // this replaces and why one place instead of fifteen.
    //
    // After the lowering on purpose: a lowered Kind (e.g. a `Dependency` folded
    // into a policy) is checked against the fields it will actually be parsed
    // with rather than the ones it was written as.
    warn_sunset_kinds(&docs);
    // `Application` lowers, so `warn_sunset_kinds` never sees it: counted on
    // the way in and announced here, once, by the same rule (ADR-0123).
    if applications > 0 {
        super::output::warn(super::po::t(
            "`kind: Application` is deprecated: write `kind: Pod` with `replicas` (ADR-0123) — it loads as that Pod meanwhile, and `delonix manifest convert --write` rewrites the file",
        ));
    }
    if application_entries > 0 {
        super::output::warn(super::po::t(
            "`applications:` in a `kind: Stack` is deprecated: move each entry to `pods:`, with its `replicas` (ADR-0123) — it loads as that Pod meanwhile",
        ));
    }
    if workload_entries > 0 {
        super::output::warn(super::po::t(
            "`workloads:` in a `kind: Stack` is deprecated: move each entry to `pods:` or `vms:` (ADR-0123) — it loads as that meanwhile",
        ));
    }
    if workloads > 0 {
        super::output::warn(super::po::t(
            "`kind: Workload` is deprecated: write the `kind: Pod` or `kind: VirtualMachine` it stands for (ADR-0123) — it loads as that meanwhile, and `delonix manifest convert --write` rewrites the file",
        ));
    }
    Ok(docs)
}

/// Announces the Kinds that still work but have a successor, ONCE per load.
///
/// Once and not per document: a manifest with twenty containers would bury the
/// rest of the output, and a warning nobody can read is a warning that teaches
/// people to ignore warnings.
///
/// This is the SUNSET half of the deprecation policy, and it is deliberately
/// quieter than the rewriting half: nothing is being changed under the writer,
/// so there is nothing they must do today — only something they should plan.
fn warn_sunset_kinds(docs: &[ManifestDoc]) {
    use std::collections::BTreeMap;
    let mut seen: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
    for d in docs {
        if d.metadata
            .annotations
            .contains_key(super::network_provider::LOWERED_FROM)
        {
            continue;
        }
        if let Some(f) = super::kinds::facts(&d.kind) {
            if let super::kinds::Form::Sunset(to) = f.form {
                let e = seen.entry(f.kind).or_insert((0, to));
                e.0 += 1;
            }
        }
    }
    for (kind, (n, to)) in seen {
        let line = if n == 1 {
            super::po::tf(
                "`kind: {kind}` still works, but `kind: {to}` is the way forward",
                &[("kind", kind), ("to", to)],
            )
        } else {
            super::po::tf(
                "`kind: {kind}` still works, but `kind: {to}` is the way forward ({n} documents here)",
                &[("kind", kind), ("to", to), ("n", &n.to_string())],
            )
        };
        super::output::warn(&line);
        // A pool has no Kind to become, so the generic line alone would send
        // the writer looking for a `Volume` that carries `overcommit`.
        if kind == super::kinds::STORAGE_POOL {
            super::output::warn(&super::po::tf(
                "a pool the administrator declared is used by a `kind: Volume` with `pool:`, \
                 with no StoragePool; `overcommit` and `alertPct` now go in the pool's entry in \
                 {file} (`delonix manifest convert` prints them)",
                &[(
                    "file",
                    &delonix_storage::allowlist::path().display().to_string(),
                )],
            ));
        }
    }
}

/// Rewrites the Kinds that folded into another one.
///
/// Kept as ONE function called from both places a document can enter the list
/// (the top-level loop and a Stack's expanded children), because a lowering that
/// only covers one of them turns a merged Kind into a document nobody claims —
/// silently, which is the failure this whole exercise exists to remove.
fn lower_legacy_kind(doc: &mut ManifestDoc) -> Result<()> {
    // The three Kinds these reductions served have been REMOVED. The refusal
    // names what to write instead of them: letting them fall into the generic
    // «unknown kind» would make a correct-until-yesterday manifest look like a
    // spelling mistake, and whoever hits it would not know whether they erred or
    // something changed under them.
    if let Some((write, why)) = removed_kind_hint(&doc.kind) {
        return Err(Error::Invalid(super::po::tf(
            "`kind: {kind}` was removed — write {write} instead ({why})",
            &[("kind", &doc.kind), ("write", write), ("why", why)],
        )));
    }
    // A `kind` this engine does not know is REFUSED BY NAME, here, before the
    // apiVersion is looked at.
    //
    // Measured on `54f78a81c`: `kind: Contaienr` under the legacy
    // `apiVersion: delonix.io/v1` passed `stack validate --strict` with «OK — 1
    // document(s), all references resolved» and `stack plan` answered «the
    // manifest declares nothing», rc 0 from both. Nothing downstream refuses an
    // unknown name: `canonical_kind` ends in `.unwrap_or(kind)` (a RESOLVER must,
    // or an alias table would swallow every new Kind), `api_version_accepted`
    // takes the legacy version for any `kind`, and the apply then has no handler
    // to run — so the document silently becomes nothing. Under a GROUP apiVersion
    // the document was refused, but for the apiVersion, blaming the one thing the
    // author got right.
    //
    // A typo in `kind:` is the one mistake a declarative file cannot afford to
    // survive: the pipeline goes green and the resource was never created.
    if !kind_is_known(&doc.kind) {
        let msg = match nearest_kind(&doc.kind) {
            Some(near) => super::po::tf(
                "`kind: {kind}` is not a Kind this engine knows — did you mean `kind: {near}`? \
                 (`delonix api-resources` lists them all)",
                &[("kind", &doc.kind), ("near", near)],
            ),
            None => super::po::tf(
                "`kind: {kind}` is not a Kind this engine knows (`delonix api-resources` lists \
                 them all)",
                &[("kind", &doc.kind)],
            ),
        };
        return Err(Error::Invalid(msg));
    }
    Ok(())
}

/// Whether the engine has a Kind under this spelling: the registry, or one of
/// the alias spellings `canonical_kind` resolves.
///
/// Case-insensitive, like `canonical_kind` — `kind: vm` reaches the VM handler,
/// so it must not be refused here.
fn kind_is_known(kind: &str) -> bool {
    super::kinds::all().any(|f| f.kind.eq_ignore_ascii_case(kind))
        || KIND_ALIASES
            .iter()
            .any(|(spelling, _)| spelling.eq_ignore_ascii_case(kind))
}

/// The known Kind closest to a misspelling, when one is close enough to name.
///
/// Edit distance over the lower-cased names, with the threshold tied to the
/// LENGTH of what was written: a third of it, at most three. A fixed threshold
/// of, say, two would answer `kind: Pid` with «did you mean `Pod`?» (useful) and
/// `kind: Job2` with «did you mean `Job`?» (useful), but also `kind: Node` typed
/// as `kind: Code` — and a wrong guess sends the author to rewrite a line that
/// was never the problem. Nothing close enough: the message names no candidate
/// rather than inventing one.
fn nearest_kind(kind: &str) -> Option<&'static str> {
    let typed = kind.to_ascii_lowercase();
    let budget = (typed.chars().count() / 3).min(3);
    if budget == 0 {
        return None;
    }
    super::kinds::all()
        .map(|f| f.kind)
        .filter_map(|known| {
            let d = edit_distance(&typed, &known.to_ascii_lowercase());
            (d <= budget).then_some((d, known))
        })
        .min_by_key(|(d, known)| (*d, known.len()))
        .map(|(_, known)| known)
}

/// Levenshtein distance, two rows instead of the full matrix.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// What to write instead of a Kind that was removed, and why.
///
/// A function and not a `match` at the point of refusal: the same question is
/// asked by the load and by the guard over the published examples, and two
/// copies drift the day a fourth Kind goes.
fn removed_kind_hint(kind: &str) -> Option<(&'static str, &'static str)> {
    REMOVED_KINDS
        .iter()
        .find(|(removed, ..)| *removed == kind)
        .map(|(_, write, why)| (*write, *why))
}

/// The Kinds that were removed: name, what to write instead, and why. A table,
/// because a plugin may not take these names either (`cmd::plugin`).
pub(crate) const REMOVED_KINDS: &[(&str, &str, &str)] = &[
    (
        "Storage",
        "`kind: Volume` with an `nfs:`/`cifs:`/`webdav:` block",
        "the same VolumeStore, described once instead of twice",
    ),
    (
        "ShareVolume",
        "`kind: Volume` with a `share:` block",
        "a share always was a volume with a parent",
    ),
    (
        "Egress",
        "`kind: NetworkPolicy` with `direction: egress`",
        "one struct, one validator, one apply — the direction is a field",
    ),
];

/// Filters the documents of a specific `kind` (exact comparison, e.g. `k::CONTAINER`).
pub fn of_kind<'a>(docs: &'a [ManifestDoc], kind: &str) -> Vec<&'a ManifestDoc> {
    docs.iter().filter(|d| d.kind == kind).collect()
}

/// Re-deserializes the raw `spec` of a document into its Kind's typed type.
pub fn spec_of<T: for<'de> Deserialize<'de>>(doc: &ManifestDoc) -> Result<T> {
    serde_yaml::from_value(doc.spec.clone()).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf(
                "{kind} '{name}': invalid spec",
                &[("kind", &doc.kind), ("name", &doc.metadata.name)],
            )
        ))
    })
}

/// Warns (stderr, NOT an error) for each top-level key of the `spec` that is not in
/// `known`. The specs deliberately do not have `deny_unknown_fields` — a
/// `delonix.io/v1` manifest written for a more recent binary may bring fields that
/// this one does not know yet, and in that case we want to ignore them and proceed, not
/// abort. But the common case of an unknown field is a TYPO (`memroy:`),
/// and an IaaS should never apply a default silently when the user
/// clearly meant something else. Hence the clear and actionable warning.
///
/// `known` must contain ALL the accepted names (the canonical one and each `alias`) — there is
/// a test per Kind that ensures the `examples/` do not trigger any warning,
/// stopping the drift between this list and the struct.
/// Like [`warn_unknown_fields`], but for the keys of a NESTED block
/// (`spec.<block>`).
///
/// The top-level warning only ever looks at the spec's own keys, so a typo
/// inside a block — `serverr:` in a `spec.nfs` — was swallowed and simply became
/// "no server". The blocks only appeared when `kind: Storage` folded into
/// `kind: Volume`; before that there was nothing nested to get wrong.
/// `block` may name a NESTED path with dots (`provision.truenas`) — a block can
/// itself hold a block, and the vendor key of `spec.provision` is one.
pub fn warn_unknown_fields_in(doc: &ManifestDoc, block: &str, known: &[&str]) {
    let mut cur = &doc.spec;
    for seg in block.split('.') {
        match cur.get(seg) {
            Some(v) => cur = v,
            None => return,
        }
    }
    let serde_yaml::Value::Mapping(m) = cur else {
        return;
    };
    for (k, _) in m {
        let Some(key) = k.as_str() else { continue };
        if known.contains(&key) {
            continue;
        }
        count_unknown_field_warning(doc, &format!("spec.{block}.{key}"));
        super::output::warn(&super::po::tf(
            "{kind} '{name}': unknown field '{key}' in spec.{block} (check the spelling)",
            &[
                ("kind", &doc.kind),
                ("name", &doc.metadata.name),
                ("key", key),
                ("block", block),
            ],
        ));
    }
}

/// How many unknown-field warnings this process has emitted.
///
/// Exists so a command can REPORT what it warned about instead of ending on a
/// bare `OK`: `stack validate` printed the warning and then declared the
/// manifest fine on the next line, which is the same "says yes about work it did
/// not do" this engine removes everywhere else. `--strict` turns the count into
/// an exit code, for a CI that wants the typo to stop the pipeline.
pub static UNKNOWN_FIELD_WARNINGS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The count so far.
pub fn unknown_field_warnings() -> usize {
    UNKNOWN_FIELD_WARNINGS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Counts one unknown field, and keeps where it was (`<Kind> '<name>'
/// spec.<path>`) for the refusal [`load`] ends on.
pub(crate) fn count_unknown_field_warning(doc: &ManifestDoc, path: &str) {
    count_unknown_at(&doc.kind, &doc.metadata.name, path);
}

/// The same, named rather than taken off a document: the checks over the two
/// levels serde owns run before any `ManifestDoc` exists, because a document
/// whose `metadata` has a typo still deserializes -- in silence, which is the
/// defect.
pub(crate) fn count_unknown_at(kind: &str, name: &str, path: &str) {
    THREAD_UNKNOWN.with(|c| c.borrow_mut().push(format!("{kind} '{name}' {path}")));
    UNKNOWN_FIELD_WARNINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub fn warn_unknown_fields(doc: &ManifestDoc, known: &[&str]) {
    for key in unknown_fields(doc, known) {
        count_unknown_field_warning(doc, &format!("spec.{key}"));
        eprintln!(
            "{}",
            super::po::tf(
                "WARNING: {kind} '{name}': unknown field '{key}' in spec (check the spelling)",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("key", &key)
                ],
            )
        );
    }
}

/// Pure core of `warn_unknown_fields`: returns the top-level keys of the `spec` that
/// are not in `known`. Separated so the drift tests (`examples/` should never
/// produce unknown keys) can assert on the result.
pub fn unknown_fields(doc: &ManifestDoc, known: &[&str]) -> Vec<String> {
    let serde_yaml::Value::Mapping(map) = &doc.spec else {
        return Vec::new();
    };
    map.keys()
        .filter_map(|k| k.as_str())
        .filter(|key| !known.contains(key))
        .map(str::to_string)
        .collect()
}

/// The accepted JSON keys of a struct, read from the SAME `JsonSchema` the
/// manifest schema is built from — so a drift-guard written with it tracks the
/// struct automatically. Add a field and the schema gains a property; the guard
/// then fails until the hand-kept `*_FIELDS` const is updated to match. This is
/// what `SHAREVOLUME_SPEC_FIELDS` lacked: nothing tied the list to the block, so
/// it drifted silently. Sorted, so callers can `assert_eq!` against a sorted
/// const without caring about order.
#[cfg(test)]
pub(crate) fn schema_field_names<T: schemars::JsonSchema>() -> Vec<String> {
    let generator = schemars::generate::SchemaSettings::draft2020_12().into_generator();
    let root = generator.into_root_schema_for::<T>();
    let mut names: Vec<String> = serde_json::to_value(root)
        .ok()
        .as_ref()
        .and_then(|v| v.get("properties"))
        .and_then(|p| p.as_object())
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    /// ADR-0088 A2: a document that carries a top-level `status:` block loads and
    /// the status is IGNORED — it is not spec, and nobody writes it. This is what
    /// lets `delonix get -o yaml` (which may print a DERIVED status) round-trip
    /// back through `apply` without the status being mistaken for desired state.
    #[test]
    fn a_top_level_status_is_accepted_and_ignored() {
        let text = "apiVersion: compute.delonix.io/v1alpha1\n\
                    kind: Container\n\
                    metadata: {name: web}\n\
                    spec: {image: nginx}\n\
                    status:\n\
                    \x20\x20conditions:\n\
                    \x20\x20\x20\x20- {type: Ready, status: \"True\"}\n";
        let docs = super::load_str(text, "test").expect("a document with status: must load");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].kind, "Container");
        assert_eq!(docs[0].metadata.name, "web");
        // The status did not leak into the spec the engine acts on.
        assert!(docs[0].spec.get("status").is_none());
        assert!(docs[0].spec.get("conditions").is_none());
    }

    /// Every Kind this restructuring RENAMES keeps its old spelling working.
    ///
    /// The table is the point: each row is a promise made in
    /// `docs/cli-stability.md` — a renamed name stays accepted as an alias —
    /// and a rename landing without its row here is a manifest in somebody's
    /// git that stops loading. Grows one line per rename as the remaining ones
    /// land.
    ///
    /// An alias is SILENT, unlike a deprecation. A rename changes nothing about
    /// what the document means, so there is nothing for the writer to migrate;
    /// a SUNSET Kind does warn, because a successor exists. Warning on a pure
    /// rename would train people to ignore warnings.
    /// The three removed Kinds (`Storage`/`ShareVolume`/`Egress`) refuse by
    /// NAMING the replacement.
    ///
    /// A removal that fell into the generic «unknown kind» would make a
    /// correct-until-yesterday manifest look like a spelling mistake, and whoever
    /// hits it would not know whether they erred or something changed under them.
    /// This test replaces the seven that proved the REDUCTION — the behaviour that
    /// no longer exists.
    #[test]
    fn a_removed_kind_refuses_by_naming_its_replacement() {
        for (kind, expect) in [
            ("Storage", "`kind: Volume`"),
            ("ShareVolume", "`share:`"),
            ("Egress", "`kind: NetworkPolicy`"),
        ] {
            let mut doc: ManifestDoc = serde_yaml::from_str(&format!(
                "apiVersion: delonix.io/v1\nkind: {kind}\nmetadata: {{ name: x }}\nspec: {{}}\n"
            ))
            .unwrap();
            let e = lower_legacy_kind(&mut doc).unwrap_err().to_string();
            assert!(e.contains("was removed"), "{kind}: {e}");
            assert!(
                e.contains(expect),
                "{kind} does not name the replacement: {e}"
            );
        }
        // And a Kind that STAYS is not caught by the refusal.
        let mut ok: ManifestDoc = serde_yaml::from_str(
            "apiVersion: storage.delonix.io/v1alpha1\nkind: Volume\nmetadata: { name: v }\nspec: {}\n",
        )
        .unwrap();
        assert!(lower_legacy_kind(&mut ok).is_ok());
    }

    /// A removed Kind has NO field allowlist. `lower_legacy_kind` refuses it
    /// before `check_unknown_fields` ever runs, so an arm in `spec_fields_for`
    /// for one of these would be unreachable — and `SHAREVOLUME_SPEC_FIELDS`
    /// proved the cost: it listed `storageRef/quota/alertPct` long after the
    /// live `share:` block became `from`, a second field-list drifting from the
    /// resource it claimed to describe. This guard keeps a dead arm from
    /// growing back: the fields of `Storage`/`ShareVolume`/`Egress` live on
    /// `Volume`/`NetworkPolicy`, not on the removed spelling.
    #[test]
    fn a_removed_kind_has_no_field_allowlist() {
        for kind in ["Storage", "ShareVolume", "Egress"] {
            assert!(
                removed_kind_hint(kind).is_some(),
                "{kind} should be a removed Kind"
            );
            assert!(
                spec_fields_for(kind).is_none(),
                "{kind} is refused at load — a `spec_fields_for` arm for it is dead code"
            );
        }
    }

    #[test]
    fn a_renamed_kind_keeps_answering_to_its_old_name() {
        for (old, new) in [
            ("Tunnel", "Gateway"),
            ("VirtualMachine", "VirtualMachine"),
            ("NetworkPolicy", "NetworkPolicy"),
            ("Cluster", "KubernetesCluster"),
        ] {
            assert_eq!(canonical_kind(old), new, "{old} stopped resolving");
            assert_eq!(canonical_kind(new), new, "{new} does not resolve to itself");
            // Casing is not part of the promise being kept, but it is part of
            // the one `canonical_kind` already made — a half-measure would let
            // a `kind: tunnel` be ignored in silence.
            assert_eq!(canonical_kind(&old.to_ascii_lowercase()), new);
            assert_eq!(canonical_kind(&old.to_ascii_uppercase()), new);
        }
    }

    /// The promise `docs/cli-stability.md` makes and ADR-0020 chose to keep:
    /// `apiVersion: delonix.io/v1` only changes with a `v2`, and a `v2` does not
    /// ship without `v1` still being accepted. Clean cut for COMMANDS, a step
    /// down for MANIFESTS — a file in git does not break because the engine
    /// reorganised its groups.
    #[test]
    fn the_legacy_api_version_keeps_loading_for_every_kind() {
        for f in super::super::kinds::all() {
            assert!(
                api_version_accepted(f.kind, LEGACY_API_VERSION),
                "{}: delonix.io/v1 stopped loading",
                f.kind
            );
        }
    }

    /// And the new group is accepted too — otherwise the column would be a
    /// value nothing reads, which is the decoration this repo keeps deleting.
    #[test]
    fn each_kind_accepts_its_own_group() {
        for f in super::super::kinds::all() {
            assert!(
                api_version_accepted(f.kind, f.api_version),
                "{}: does not accept its own {}",
                f.kind,
                f.api_version
            );
        }
    }

    /// The group is part of the identity: a `kind: Pod` under
    /// `storage.delonix.io/…` is a mistake worth catching, not a spelling to
    /// shrug at. Without this, the per-Kind check could be relaxed to «any
    /// known version» and nothing would notice.
    #[test]
    fn a_kind_does_not_accept_another_kinds_group() {
        let volume = super::super::kinds::all()
            .find(|f| f.kind == "Volume")
            .unwrap();
        let pod = super::super::kinds::all()
            .find(|f| f.kind == "Pod")
            .unwrap();
        assert_ne!(
            volume.api_version, pod.api_version,
            "pick two Kinds that differ"
        );
        assert!(!api_version_accepted("Volume", pod.api_version));
        assert!(!api_version_accepted("Pod", volume.api_version));
    }

    #[test]
    fn an_invented_group_is_refused() {
        assert!(!api_version_accepted("Volume", "acme.io/v9"));
        assert!(!api_version_accepted("Volume", ""));
        // A Kind this engine does not serve gets the legacy form and nothing
        // else — there is no group of its own to name.
        assert!(api_version_accepted("NoSuchKind", LEGACY_API_VERSION));
        assert!(!api_version_accepted(
            "NoSuchKind",
            "compute.delonix.io/v1alpha1"
        ));
    }

    /// ADR-0086 D1/D5: the nine old groups collapse into six at `v1beta1`; the
    /// legacy and an already-`v1beta1` value are left alone (no conversion).
    #[test]
    fn convert_api_version_collapses_groups_to_v1beta1() {
        let cases = [
            ("security.delonix.io/v1alpha1", "policy.delonix.io/v1beta1"),
            ("artifact.delonix.io/v1alpha1", "core.delonix.io/v1beta1"),
            ("gitops.delonix.io/v1alpha1", "core.delonix.io/v1beta1"),
            (
                "gateway.delonix.io/v1alpha1",
                "networking.delonix.io/v1beta1",
            ),
            (
                "infrastructure.delonix.io/v1alpha1",
                "cluster.delonix.io/v1beta1",
            ),
            // A kept group is only a version bump.
            ("compute.delonix.io/v1alpha1", "compute.delonix.io/v1beta1"),
            ("storage.delonix.io/v1alpha1", "storage.delonix.io/v1beta1"),
        ];
        for (old, new) in cases {
            assert_eq!(convert_api_version(old).as_deref(), Some(new), "{old}");
        }
        // Nothing to convert: the shared legacy and an already-converted value.
        assert_eq!(convert_api_version(LEGACY_API_VERSION), None);
        assert_eq!(convert_api_version("core.delonix.io/v1beta1"), None);
        // A provider group (ADR-0086 D6) is NOT a domain group: it is left as
        // written, never bumped to v1beta1.
        assert_eq!(convert_api_version("proxmox.delonix.io/v1alpha1"), None);
        // Every Kind's CURRENT apiVersion is a conversion fixed point (the
        // string rule for domain Kinds, and proxmox for `SystemContainer`).
        for f in super::super::kinds::all() {
            assert_eq!(convert_api_version(f.api_version), None, "{}", f.kind);
            assert_eq!(
                convert_api_version_for(f.kind, f.api_version),
                None,
                "{}",
                f.kind
            );
        }
    }

    /// `SystemContainer` is the provider-Kind exception (ADR-0086 D6): a `compute`
    /// apiVersion of ANY version converts to the `proxmox` group, where the
    /// string-only rule would keep it in `compute`.
    #[test]
    fn system_container_converts_to_the_provider_group() {
        use super::super::kinds::SYSTEM_CONTAINER;
        for old in ["compute.delonix.io/v1alpha1", "compute.delonix.io/v1beta1"] {
            assert_eq!(
                convert_api_version_for(SYSTEM_CONTAINER, old).as_deref(),
                Some("proxmox.delonix.io/v1alpha1"),
                "{old}"
            );
        }
        // Already there: idempotent.
        assert_eq!(
            convert_api_version_for(SYSTEM_CONTAINER, "proxmox.delonix.io/v1alpha1"),
            None
        );
        // The same compute apiVersion on a DOMAIN Kind stays in compute.
        assert_eq!(
            convert_api_version_for("Container", "compute.delonix.io/v1alpha1").as_deref(),
            Some("compute.delonix.io/v1beta1")
        );
    }

    /// `manifest convert` rewrites ONLY the apiVersion lines, preserves comments
    /// and layout, and is idempotent — converting a converted file changes
    /// nothing (the round-trip property ADR-0086 D5 asks for).
    #[test]
    fn convert_manifest_text_rewrites_only_apiversion_and_is_idempotent() {
        let old = "# a comment\n\
                   apiVersion: artifact.delonix.io/v1alpha1\n\
                   kind: Image\n\
                   metadata: { name: base }  # keep me\n\
                   spec: { ref: alpine }\n";
        let (converted, changes) = convert_manifest_text(old);
        assert_eq!(
            changes,
            vec![(
                "artifact.delonix.io/v1alpha1".to_string(),
                "core.delonix.io/v1beta1".to_string(),
            )]
        );
        assert!(converted.contains("apiVersion: core.delonix.io/v1beta1"));
        // Comments and every other line are byte-preserved.
        assert!(converted.contains("# a comment\n"));
        assert!(converted.contains("metadata: { name: base }  # keep me\n"));
        assert!(converted.contains("spec: { ref: alpine }\n"));
        // Idempotent: a second convert is a no-op.
        let (again, changes2) = convert_manifest_text(&converted);
        assert!(changes2.is_empty());
        assert_eq!(again, converted);
    }

    /// Every DOMAIN group is `<name>.delonix.io/v1beta1` — one shape, so a reader
    /// can predict the next one. The catalog is born at `v1beta1` (ADR-0086 D2);
    /// the old `v1alpha1` groups no longer appear in the table (they load
    /// CONVERTED, `convert_api_version_for`). A PROVIDER group (ADR-0086 D6, the
    /// `proxmox` group `SystemContainer` moved to) carries its OWN version and is
    /// the deliberate exception, alongside the legacy `delonix.io/v1`.
    #[test]
    fn every_group_follows_one_shape() {
        for f in super::super::kinds::all() {
            let v = f.api_version;
            assert!(
                v.ends_with(".delonix.io/v1beta1") && !v.starts_with('.')
                // The provider group moves on its own cadence (D6).
                || f.kind == super::super::kinds::SYSTEM_CONTAINER
                    && v == "proxmox.delonix.io/v1alpha1",
                "{}: {v:?} is not a domain <group>.delonix.io/v1beta1 nor the provider exception",
                f.kind
            );
        }
    }

    use super::*;

    #[test]
    fn parse_multi_doc_with_different_kinds() {
        let text = "\
apiVersion: delonix.io/v1
kind: Network
metadata: { name: appnet }
spec: { driver: bridge }
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: pgdata }
spec: { driver: local }
---
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: \"alpine:3.19\" }
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-manifest-test.yaml");
        std::fs::write(&p, text).unwrap();
        let docs = load(&p).unwrap();
        assert_eq!(docs.len(), 3);
        assert_eq!(docs[0].kind, "Network");
        assert_eq!(docs[0].metadata.name, "appnet");
        assert_eq!(docs[2].kind, "Container");
    }

    #[test]
    fn workload_lowers_to_underlying_kind_through_load() {
        // End-to-end through the real load() path: a Workload does not survive —
        // it becomes its underlying Kind, inheriting name/namespace. (ADR-0001)
        let text = "\
apiVersion: delonix.io/v1
kind: Workload
metadata: { name: web, namespace: prod }
spec:
  type: container
  container: { image: \"nginx:alpine\" }
---
apiVersion: delonix.io/v1
kind: Workload
metadata: { name: db }
spec:
  type: vm
  vm: { disk: \"golden.qcow2\" }
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-workload-test.yaml");
        std::fs::write(&p, text).unwrap();
        let docs = load(&p).unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].kind, "Container");
        assert_eq!(docs[0].metadata.name, "web");
        assert_eq!(docs[0].metadata.namespace.as_deref(), Some("prod"));
        assert_eq!(docs[1].kind, "VirtualMachine");
        assert_eq!(docs[1].metadata.name, "db");
        // No `Workload` doc survives the load.
        assert!(of_kind(&docs, "Workload").is_empty());
    }

    #[test]
    fn of_kind_filters_correctly() {
        let text = "\
apiVersion: delonix.io/v1
kind: Network
metadata: { name: a }
spec: {}
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: b }
spec: {}
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-manifest-test2.yaml");
        std::fs::write(&p, text).unwrap();
        let docs = load(&p).unwrap();
        assert_eq!(of_kind(&docs, "Network").len(), 1);
        assert_eq!(of_kind(&docs, "Volume").len(), 1);
        assert_eq!(of_kind(&docs, "VirtualMachine").len(), 0);
    }

    #[test]
    fn kind_vm_canonicalizes_to_virtualmachine() {
        let text = "\
apiVersion: delonix.io/v1
kind: VirtualMachine
metadata: { name: node1 }
spec: { disk: k8s-golden }
---
apiVersion: delonix.io/v1
kind: VM
metadata: { name: node2 }
spec: { disk: k8s-golden }
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-manifest-vm-alias.yaml");
        std::fs::write(&p, text).unwrap();
        let docs = load(&p).unwrap();
        // Both synonyms become the canonical `Vm`, caught by `of_kind`.
        assert_eq!(of_kind(&docs, "VirtualMachine").len(), 2);
        assert_eq!(docs[0].kind, "VirtualMachine");
        assert_eq!(docs[1].kind, "VirtualMachine");
    }

    /// Every Kind survives a round-trip through its typed spec without losing or changing a
    /// field — proved against the manifests the project SHIPS, not against fixtures written
    /// to pass.
    ///
    /// `filled_spec` is what `--dry-run` prints: the spec re-serialized through the typed
    /// struct, so every `#[serde(default)]` materializes. If a Kind's `Serialize` drops a
    /// field its `Deserialize` accepts (or renames one on the way out), feeding the output
    /// back in produces something DIFFERENT the second time — and the user is looking at a
    /// dry-run that does not describe what will be applied. Asserting `once == twice`
    /// catches exactly that asymmetry.
    ///
    /// Driven by `examples/`, so a new example is covered the day it lands and nobody has to
    /// remember to add a case here. `nas-vm-cloud-config.yaml` is skipped by CONTENT (it is
    /// cloud-init, not a delonix manifest) rather than by name, and the test fails if the
    /// directory ever stops holding manifests — a green run over zero files would be the
    /// most comfortable kind of lie.
    ///
    /// **What it catches, and what it does not — both measured, not assumed.** Renaming the
    /// serialization of `NetworkSpec::subnet` (which `examples/networking/network.yaml` sets to
    /// `10.89.0.0/24`) makes this test FAIL, as it should. Renaming `driver` does NOT, and
    /// the reason is the blind spot: the example sets `driver: bridge`, which is the
    /// DEFAULT, so the second pass loses the key, falls back to the same value and the
    /// asymmetry cancels itself out.
    ///
    /// So the guarantee is: no Kind loses a field that some published example sets to a
    /// NON-default value. A field that every example leaves at its default is not covered
    /// here, and the way to cover it is to set it in an example — which is worth doing for
    /// its own sake, since an example that only shows defaults teaches nothing either.
    /// Every `.yaml` under `examples/`, walked RECURSIVELY. The examples are
    /// grouped into per-API-group sub-folders (`compute/`, `networking/`,
    /// `storage/`, ...), so a flat `read_dir` would see the group DIRECTORIES and
    /// skip every manifest — turning both guards below vacuously green. Walking the
    /// tree is what keeps them covering the grouped files.
    fn all_example_yaml(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().and_then(|s| s.to_str()) == Some("yaml") {
                    out.push(p);
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn the_published_examples_round_trip_without_losing_fields() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let mut files = 0usize;
        let mut docs_seen = 0usize;
        let mut kinds = std::collections::BTreeSet::new();
        for path in all_example_yaml(&dir) {
            let text = std::fs::read_to_string(&path).expect("readable example");
            if !is_delonix_manifest(&text) {
                continue; // cloud-init and the like: not manifests of this engine
            }
            files += 1;
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            // That the published example even LOADS is already a claim worth making.
            let loaded = load(&path).unwrap_or_else(|e| panic!("{name}: does not load: {e}"));
            for doc in &loaded {
                docs_seen += 1;
                kinds.insert(doc.kind.clone());
                let once = filled_spec(doc)
                    .unwrap_or_else(|e| panic!("{name}: {} does not serialize: {e}", doc.kind));
                let mut again = doc.clone();
                again.spec = once.clone();
                let twice = filled_spec(&again)
                    .unwrap_or_else(|e| panic!("{name}: {} does not re-parse: {e}", doc.kind));
                assert_eq!(
                    once, twice,
                    "{name}: the round-trip of {} changed the spec — the --dry-run does not describe what will be applied",
                    doc.kind
                );
            }
        }
        assert!(
            files >= 20,
            "only {files} examples: the filter is eating manifests"
        );
        assert!(
            docs_seen >= files,
            "fewer documents than files ({docs_seen} < {files})"
        );
        // The Kinds with a typed renderer MUST show up, otherwise the test passes
        // for having exercised none of them.
        for k in ["Network", "Volume", "VirtualMachine", "Pod"] {
            assert!(
                kinds.contains(k),
                "no example covers the kind {k}: {kinds:?}"
            );
        }
        // `Container` still has its renderer, and no example may teach it any
        // more (ADR-0123, Consequences): it is exercised here instead.
        let text = "apiVersion: compute.delonix.io/v1beta1\nkind: Container\n\
                    metadata: { name: web, labels: { app: web } }\n\
                    spec:\n  image: nginx:1.27-alpine\n  network: blog-net\n\
                    \x20 ports: [\"8080:80\"]\n  expose: 80\n  secret: [db-credentials]\n\
                    \x20 volumes: [\"db-data:/var/lib/data\"]\n";
        for doc in &load_str(text, "inline Container").unwrap() {
            assert_eq!(doc.kind, "Container");
            let once = filled_spec(doc).unwrap();
            let mut again = doc.clone();
            again.spec = once.clone();
            assert_eq!(
                once,
                filled_spec(&again).unwrap(),
                "Container: the round-trip changed the spec"
            );
        }
    }

    /// `metadata.namespace` is honored exactly where the engine applies it, and the alias
    /// forms must not fall through the crack: `kind: VirtualMachine` is canonicalized
    /// BEFORE the check, so it has to end up on the honored side. Asserting the two
    /// functions together is the point — checking `kind_honors_namespace("VirtualMachine")` alone
    /// would still pass the day an alias stopped being canonicalized.
    #[test]
    fn a_namespace_is_honored_exactly_where_the_engine_applies_it() {
        for kind in [
            "Container",
            "Pod",
            "VirtualMachine",
            "Workload",
            "Stack",
            // `ShareVolume` left the list with the Kind: what honors a share's
            // namespace is now the `Volume` with a `share:` block, checked right
            // below.
        ] {
            assert!(kind_honors_namespace(kind), "{kind} must honor it");
        }
        for alias in ["VirtualMachine", "VM", "vm", "pod", "workload"] {
            assert!(
                kind_honors_namespace(canonical_kind(alias)),
                "the alias {alias} must arrive canonicalized on the honored side"
            );
        }
        // `Volume` honors it since the `ShareVolume` merge: a volume with a
        // `share:` block is scoped by the namespace (it is the data directory that
        // changes), a plain volume is not. It is the only Kind whose answer comes
        // from the DOCUMENT, which is why `honors_namespace` says yes — the
        // `load`'s warning would be wrong on a share, and a wrong warning is worse
        // than none.
        assert!(kind_honors_namespace("Volume"));
        // The old spelling NO LONGER honors anything: the Kind was removed, and
        // `load` refuses it by naming the replacement before the namespace is even
        // read.
        assert!(!kind_honors_namespace("ShareVolume"));
        // No namespace semantics today: they accept the field and do nothing with
        // it, which is precisely what is now warned about in `load`.
        for kind in [
            "Network",
            "Secret",
            "Image",
            "HTTPRoute",
            "Ingress",
            "Egress",
            "NetworkPolicy",
            "Dependency",
            "Cluster",
        ] {
            assert!(
                !kind_honors_namespace(kind),
                "{kind} does not honor it today"
            );
        }
    }

    #[test]
    fn a_misspelt_kind_is_refused_by_name_under_the_legacy_api_version() {
        // The P1 of 2026-12-16: this document passed `stack validate --strict`
        // with «OK» and planned as «the manifest declares nothing», rc 0 both.
        let err =
            triage("delonix.io/v1", "Contaienr").expect_err("a misspelt kind must be refused");
        let msg = err.to_string();
        assert!(
            msg.contains("Contaienr"),
            "the refusal must name what was written, got: {msg}"
        );
        assert!(
            msg.contains("Container"),
            "and point at the Kind meant, got: {msg}"
        );
    }

    /// Runs the kind triage on a document built from the two fields it reads.
    fn triage(api_version: &str, kind: &str) -> Result<()> {
        let yaml =
            format!("apiVersion: {api_version}\nkind: {kind}\nmetadata:\n  name: t\nspec: {{}}\n");
        let mut doc: ManifestDoc =
            serde_yaml::from_str(&yaml).expect("the test document must parse");
        lower_legacy_kind(&mut doc)
    }

    #[test]
    fn every_kind_of_the_registry_and_every_alias_passes() {
        // The guard that stops this refusal from eating a new Kind: the
        // registry IS the denominator, and the alias table its second column.
        for facts in super::super::kinds::all() {
            assert!(
                triage(facts.api_version, facts.kind).is_ok(),
                "registered kind {} must load",
                facts.kind
            );
        }
        for (spelling, _) in KIND_ALIASES {
            assert!(
                triage(LEGACY_API_VERSION, spelling).is_ok(),
                "alias spelling {spelling} must load"
            );
        }
        // And the casings `canonical_kind` promises.
        for k in ["vm", "VM", "virtualmachine", "pod", "POD"] {
            assert!(
                triage(LEGACY_API_VERSION, k).is_ok(),
                "casing {k} must load"
            );
        }
    }

    #[test]
    fn every_kind_written_in_the_published_examples_passes_the_triage() {
        // `examples/` is the corpus the repo tells people to copy. A refusal
        // that eats one of these is a refusal that eats a working manifest.
        for kind in [
            "Bucket",
            "ComputePlacement",
            "Config",
            "Dependency",
            "Environment",
            "Gateway",
            "GitOpsSource",
            "HTTPRoute",
            "Image",
            "Ingress",
            "IPAddress",
            "IPPool",
            "Job",
            "KubernetesCluster",
            "Network",
            "NetworkAccessRule",
            "NetworkPolicy",
            "NetworkRoute",
            "Pipeline",
            "Pod",
            "Router",
            "RuntimePolicy",
            "Secret",
            "Service",
            "Snapshot",
            "Stack",
            "SystemContainer",
            "VirtualMachine",
            "Vm",
            "Volume",
        ] {
            assert!(
                triage(LEGACY_API_VERSION, kind).is_ok(),
                "kind {kind} is written in examples/ and must load"
            );
        }
    }

    #[test]
    fn a_name_too_far_from_any_kind_gets_no_guess() {
        // Better no candidate than the wrong one: `nearest_kind` must not
        // answer a word that happens to be short.
        assert_eq!(nearest_kind("Zzzzzzzzzzzz"), None);
        assert_eq!(nearest_kind("x"), None, "a 1-char name has no budget");
        // And it must find the obvious one.
        assert_eq!(nearest_kind("Contaienr"), Some("Container"));
        assert_eq!(nearest_kind("Volumne"), Some("Volume"));
    }

    #[test]
    fn edit_distance_is_symmetric_and_zero_on_equals() {
        assert_eq!(edit_distance("pod", "pod"), 0);
        assert_eq!(edit_distance("pod", "pid"), 1);
        assert_eq!(edit_distance("", "pod"), 3);
        assert_eq!(edit_distance("pod", ""), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(
            edit_distance("contaienr", "container"),
            edit_distance("container", "contaienr")
        );
    }

    #[test]
    fn canonical_kind_is_case_insensitive_for_vm() {
        // Any plausible casing from another tool resolves to `Vm`.
        for k in [
            "VirtualMachine",
            "VM",
            "vm",
            "VirtualMachine",
            "virtualMachine",
            "VIRTUALMACHINE",
        ] {
            assert_eq!(
                canonical_kind(k),
                "VirtualMachine",
                "kind {k:?} should canonicalize to VirtualMachine"
            );
        }
        // Non-Vm Kinds pass through intact (we don't invent synonyms).
        assert_eq!(canonical_kind("Container"), "Container");
        assert_eq!(canonical_kind("Storage"), "Storage");
    }

    #[test]
    fn metadata_labels_annotations_optional() {
        let text = "\
apiVersion: delonix.io/v1
kind: Container
metadata:
  name: web
  labels: { tier: frontend }
  annotations: { note: exemplo }
spec: { image: alpine }
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: sem-labels }
spec: {}
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-manifest-meta.yaml");
        std::fs::write(&p, text).unwrap();
        let docs = load(&p).unwrap();
        assert_eq!(
            docs[0].metadata.labels.get("tier").map(String::as_str),
            Some("frontend")
        );
        assert_eq!(
            docs[0].metadata.annotations.get("note").map(String::as_str),
            Some("exemplo")
        );
        // Without a labels/annotations block → empty maps, never an error.
        assert!(docs[1].metadata.labels.is_empty());
        assert!(docs[1].metadata.annotations.is_empty());
    }

    /// **A Kind whose `actual()` scopes by namespace must scope in the plan name
    /// too**, or the two sides name the same resource differently and the plan
    /// never converges.
    ///
    /// `kind: Pipeline` shipped in exactly that state: `pipeline::actual()`
    /// built `scoped_plan_name(&rec.namespace, &rec.name)` while `plan_name`
    /// left it bare, because the match below listed `Container`, `Service` and
    /// `GitOpsSource` only. Measured 2026-12-15 against the real binary: a
    /// pipeline in namespace `production` was created, its record written to
    /// `<root>/pipelines/production.web.json`, and the NEXT `plan` of the same
    /// file still reported `+ Pipeline/web` — «to create» — beside
    /// `= Pipeline/api` in `default`, which did converge. The ownership stamp
    /// looked up `default/web` and failed with a warning, and a `--prune` would
    /// have read the record as an orphan.
    ///
    /// `Pod` is deliberately absent: it is `Namespaced::Always` and its
    /// `actual()` yields the bare name on BOTH sides, which is consistent.
    /// Scoping one side only is the defect.
    #[test]
    fn a_namespaced_pipeline_has_the_same_plan_name_on_both_sides() {
        let docs = load_str(
            "apiVersion: core.delonix.io/v1beta1\nkind: Pipeline\nmetadata: { name: web, namespace: production }\nspec: {}\n---\napiVersion: core.delonix.io/v1beta1\nkind: Pipeline\nmetadata: { name: web }\nspec: {}\n",
            "t",
        )
        .unwrap();
        let names: Vec<String> = docs.iter().map(plan_name).collect();
        assert_eq!(
            names,
            ["production/web", "web"],
            "a Pipeline outside `default` must carry its namespace in the plan name, \
             because `pipeline::actual()` builds the same form from the record"
        );
        // The round trip is what the ownership stamp and `destroy_one` rely on:
        // they split the plan name back into `(namespace, name)` to reach the
        // record. A one-way scoping is what made `stamp` look for `default/web`.
        for n in &names {
            let (ns, name) = split_plan_name(n);
            assert_eq!(scoped_plan_name(ns, name), *n);
        }
    }

    #[test]
    fn homonym_containers_and_services_in_two_namespaces_have_distinct_plan_names() {
        let docs = load_str(
            "apiVersion: delonix.io/v1\nkind: Container\nmetadata: { name: db, namespace: teamA }\nspec: { image: alpine }\n---\napiVersion: delonix.io/v1\nkind: Container\nmetadata: { name: db, namespace: teamB }\nspec: { image: alpine }\n---\napiVersion: delonix.io/v1\nkind: Container\nmetadata: { name: db }\nspec: { image: alpine }\n",
            "t",
        )
        .unwrap();
        let names: Vec<String> = docs.iter().map(plan_name).collect();
        assert_eq!(names, ["teamA/db", "teamB/db", "db"]);
        for n in &names {
            let (ns, name) = split_plan_name(n);
            assert_eq!(scoped_plan_name(ns, name), *n);
        }
        // Planned against what is on the node, each resolves to its own entry.
        let desired: Vec<_> = docs
            .iter()
            .map(|d| crate::cmd::reconcile::Desired {
                kind: "Container".into(),
                name: plan_name(d),
                fields: Default::default(),
                converges: true,
                ownable: true,
            })
            .collect();
        let actual: Vec<_> = names
            .iter()
            .map(|n| crate::cmd::reconcile::Actual {
                kind: "Container".into(),
                name: n.clone(),
                fields: Default::default(),
                owner: Some("s".into()),
                last_applied: None,
                protect: false,
            })
            .collect();
        let plan = crate::cmd::reconcile::plan(&desired, &actual, "s");
        assert!(
            plan.iter()
                .all(|c| c.diffs.is_empty() && !format!("{:?}", c.action).contains("Delete")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_typo_is_refused_before_any_effect_and_lenient_restores_the_old_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("m.yaml");
        std::fs::write(
            &p,
            "apiVersion: delonix.io/v1\nkind: Container\nmetadata: { name: web }\nspec: { image: alpine, memroy: 2G }\n",
        )
        .unwrap();
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("not understood"), "{err}");
        // The refusal names the field itself: «listed above» pointed at a
        // warning that said «ignored», next to «nothing was applied».
        assert!(err.contains("Container 'web' spec.memroy"), "{err}");
        assert!(err.contains("nothing was applied"), "{err}");
        assert!(!err.contains("listed above"), "{err}");
        assert!(load_lenient(&p).is_ok());
        std::fs::write(
            &p,
            "apiVersion: delonix.io/v1\nkind: Container\nmetadata: { name: web }\nspec: { image: alpine }\n",
        )
        .unwrap();
        assert!(load(&p).is_ok());
    }

    /// A field a Kind refuses by name keeps its own code under the strict
    /// load: DX-1540, not the «not understood» of a typo — and the lenient
    /// load refuses it too, because nothing about it is a spelling mistake.
    #[test]
    fn a_field_refused_by_name_keeps_its_own_code_under_the_strict_load() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("m.yaml");
        std::fs::write(
            &p,
            "apiVersion: compute.delonix.io/v1alpha1\nkind: SystemContainer\nmetadata: { name: t }\nspec: { image: alpine:3.20, unprivileged: false }\n",
        )
        .unwrap();
        for err in [load(&p).unwrap_err(), load_lenient(&p).unwrap_err()] {
            assert_eq!(err.number(), 1540, "{err}");
            assert!(!err.to_string().contains("not understood"), "{err}");
        }
        // The same for a pool field that is the administrator's.
        std::fs::write(
            &p,
            "apiVersion: storage.delonix.io/v1alpha1\nkind: StoragePool\nmetadata: { name: media }\nspec: { driver: dir, path: /srv/x }\n",
        )
        .unwrap();
        let err = load(&p).unwrap_err();
        assert_eq!(err.number(), 1217, "{err}");
        assert!(err.to_string().contains("`driver`") && err.to_string().contains("`path`"));
        // Inside a Stack too.
        std::fs::write(
            &p,
            "apiVersion: core.delonix.io/v1alpha1\nkind: Stack\nmetadata: { name: s }\nspec:\n  systemContainers:\n    - name: t\n      spec: { image: alpine:3.20, privileged: true }\n",
        )
        .unwrap();
        assert_eq!(load(&p).unwrap_err().number(), 1540);
    }

    #[test]
    fn a_probe_inside_a_pod_member_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("m.yaml");
        std::fs::write(
            &p,
            "apiVersion: delonix.io/v1\nkind: Pod\nmetadata: { name: p }\nspec:\n  containers:\n    - name: a\n      image: alpine\n      livenessProbe: { httpGet: { path: /, port: 80 } }\n",
        )
        .unwrap();
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("not understood"), "{err}");
        assert!(
            err.contains("Pod 'p' spec.containers[0].livenessProbe"),
            "{err}"
        );
        // `readinessProbe` is a field since ADR-0127; the same file with it loads.
        std::fs::write(
            &p,
            "apiVersion: delonix.io/v1\nkind: Pod\nmetadata: { name: p }\nspec:\n  containers:\n    - name: a\n      image: alpine\n      readinessProbe: { httpGet: { path: /, port: 80 } }\n",
        )
        .unwrap();
        assert!(load(&p).is_ok());
    }

    /// A typo INSIDE a Volume's blocks is refused by the load, like one at the
    /// top of the spec — not warned about by the apply after the load let it
    /// through. Measured on origin/main 2026-10-22: `spec.nfs.readOnlyy: true`
    /// passed `validate` (OK) and `plan`, and `apply` only warned and went on to
    /// mount the export READ-WRITE; `spec.share.fromm` was not seen at all.
    #[test]
    fn a_typo_inside_a_volume_block_is_refused_by_the_load() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("m.yaml");
        for (spec, field) in [
            (
                "nfs: { server: 192.0.2.1, share: /export/x, readOnlyy: true }",
                "Volume 'v' spec.nfs.readOnlyy",
            ),
            (
                "cifs: { server: 192.0.2.1, share: x, mountOptionz: vers=3 }",
                "Volume 'v' spec.cifs.mountOptionz",
            ),
            ("share: { from: x, fromm: y }", "Volume 'v' spec.share.fromm"),
            (
                "provision: { truenas: { url: 'https://nas', dataset: tank/x, datasett: tank/y } }",
                "Volume 'v' spec.provision.truenas.datasett",
            ),
            (
                "provision: { truenass: { url: 'https://nas' } }",
                "Volume 'v' spec.provision.truenass",
            ),
            (
                "provision: { truenas: { url: 'https://nas', dataset: tank/x, share: { networks: [10.0.0.0/24], readOnlyy: true } } }",
                "Volume 'v' spec.provision.truenas.share.readOnlyy",
            ),
            (
                "provision: { truenas: { url: 'https://nas', dataset: tank/x, owner: { uid: 1, gid: 1, mod: '0770' } } }",
                "Volume 'v' spec.provision.truenas.owner.mod",
            ),
        ] {
            std::fs::write(
                &p,
                format!(
                    "apiVersion: storage.delonix.io/v1alpha1\nkind: Volume\nmetadata: {{ name: v }}\nspec: {{ {spec} }}\n"
                ),
            )
            .unwrap();
            let err = load(&p).unwrap_err().to_string();
            assert!(err.contains("nothing was applied"), "{spec}: {err}");
            assert!(err.contains(field), "{spec}: {err}");
            // The lenient load (`validate`) counts the same field, so its
            // verdict is not «OK».
            let before = super::thread_unknown_fields().len();
            load_lenient(&p).unwrap();
            assert_eq!(
                super::thread_unknown_fields()[before..],
                [field.to_string()],
                "{spec}"
            );
        }
        // The same block spelt right loads, aliases included.
        for spec in [
            "nfs: { server: 192.0.2.1, share: /export/x, readOnly: true, mountOptions: vers=4 }",
            "share: { storageRef: x }",
            "provision: { truenas: { url: 'https://nas', dataset: tank/x, share: { networks: [10.0.0.0/24], maprootUser: root, readOnly: true }, owner: { uid: 1, gid: 1, mode: '0770' } } }",
        ] {
            std::fs::write(
                &p,
                format!(
                    "apiVersion: storage.delonix.io/v1alpha1\nkind: Volume\nmetadata: {{ name: v }}\nspec: {{ {spec} }}\n"
                ),
            )
            .unwrap();
            assert!(load(&p).is_ok(), "{spec}: {:?}", load(&p).err());
        }
        // And inside a Stack's `volumes:` group.
        std::fs::write(
            &p,
            "apiVersion: core.delonix.io/v1alpha1\nkind: Stack\nmetadata: { name: s }\nspec:\n  volumes:\n    - name: v\n      spec: { nfs: { server: 192.0.2.1, share: /x, readOnlyy: true } }\n",
        )
        .unwrap();
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("spec.nfs.readOnlyy"), "{err}");
    }

    #[test]
    fn unknown_fields_catches_the_typo_and_ignores_the_known() {
        let text = "\
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: alpine, memroy: 2G, restartPolicy: always }
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-manifest-unknown.yaml");
        std::fs::write(&p, text).unwrap();
        let docs = load_lenient(&p).unwrap();
        let unknown = unknown_fields(&docs[0], crate::cmd::container::CONTAINER_SPEC_FIELDS);
        // `memroy` (typo) is flagged; `image`/`restartPolicy` (canonical) are not.
        assert_eq!(unknown, vec!["memroy".to_string()]);
    }

    /// `validate` said `OK` on the line right after warning that a field had been
    /// ignored. The counter is what lets the verdict match what was printed — and
    /// lets `--strict` turn it into an exit code.
    #[test]
    fn an_ignored_field_is_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("m.yaml");
        std::fs::write(
            &p,
            "apiVersion: delonix.io/v1\nkind: Network\nmetadata:\n  name: n\nspec:\n  campoInexistente: 1\n",
        )
        .unwrap();
        let before = super::thread_unknown_fields().len();
        super::load_lenient(&p).unwrap();
        assert_eq!(
            super::thread_unknown_fields()[before..],
            ["Network 'n' spec.campoInexistente".to_string()],
            "loading a manifest with an invented field has to count ONE warning"
        );
    }

    /// Drift-guard: each file in `examples/` must parse without A single
    /// unknown field. If someone adds a field to the example but forgets the
    /// `*_SPEC_FIELDS` const (or vice versa), this test breaks — it is what keeps
    /// the lists of known fields aligned with the real schema and with the doc.
    #[test]
    fn examples_have_no_unknown_fields() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let fields_for = |kind: &str| -> Option<&'static [&'static str]> { spec_fields_for(kind) };
        for path in all_example_yaml(&dir) {
            let text = std::fs::read_to_string(&path).unwrap();
            // Distinguish "not a delonix manifest" (cloud-config, without
            // apiVersion — skip) from "it is a manifest and it is BROKEN" (has the
            // marker but the load fails — the test MUST fail, otherwise a
            // malformed example passes unnoticed). Without this distinction, the
            // guard would stay vacuously green for a broken example.
            if !is_delonix_manifest(&text) {
                continue;
            }
            let docs = load(&path).unwrap_or_else(|e| {
                panic!(
                    "{}: it is a delonix manifest but it does not parse: {e}",
                    path.display()
                )
            });
            for doc in &docs {
                // A Pod-shaped `kind: Container` (has `spec.containers`) uses a
                // different top-level field set than the flat one.
                let known = if doc.kind == "Container" && doc.spec.get("containers").is_some() {
                    Some(crate::cmd::container::POD_SPEC_FIELDS)
                } else {
                    fields_for(&doc.kind)
                };
                let Some(known) = known else {
                    continue;
                };
                let unknown = unknown_fields(doc, known);
                assert!(
                    unknown.is_empty(),
                    "{}: {} '{}' has unknown fields {:?} — update the *_SPEC_FIELDS const",
                    path.display(),
                    doc.kind,
                    doc.metadata.name,
                    unknown
                );
            }
        }
    }

    #[test]
    fn a_marked_but_broken_manifest_fails_load_and_is_not_skipped() {
        // Drift-guard contract (Fix #1): a file that HAS the `delonix.io/v1`
        // marker but is broken (here, `metadata.name` is missing) must
        // give Err on load — that is what distinguishes a malformed example (the guard
        // FAILS) from a cloud-config without a marker (the guard skips).
        let text = "\
apiVersion: delonix.io/v1
kind: Container
metadata: {}
spec: { image: alpine }
";
        assert!(is_delonix_manifest(text));
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-manifest-partido.yaml");
        std::fs::write(&p, text).unwrap();
        assert!(
            load(&p).is_err(),
            "a marked manifest with no metadata.name should fail the load"
        );
    }

    #[test]
    fn an_empty_file_is_a_clear_error() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-manifest-empty.yaml");
        std::fs::write(&p, "").unwrap();
        let err = load(&p).unwrap_err();
        assert!(format!("{err}").contains("is empty"));
    }

    #[test]
    fn resolve_path_with_no_flag_nor_file_is_a_clear_error() {
        let tmp = tempfile::tempdir().unwrap();
        let orig = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let err = resolve_path(None).unwrap_err();
        assert!(format!("{err}").contains("no manifest"));
        std::env::set_current_dir(orig).unwrap();
    }

    #[test]
    fn dry_run_render_fills_container_defaults() {
        let yaml = "\
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: nginx }
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-dryrun.yaml");
        std::fs::write(&p, yaml).unwrap();
        let docs = load(&p).unwrap();
        let out = render_with_defaults(&docs).unwrap();
        // The user only wrote `image: nginx`; the defaults must materialize.
        assert!(out.contains("image: nginx"));
        assert!(out.contains("detach: true"), "got:\n{out}"); // default_true
                                                              // `private` and not `host`: the declarative Container carries the same
                                                              // default as the imperative `run` since v0.2.0 (`default_net_private`).
        assert!(out.contains("network: private"), "got:\n{out}");
        assert!(out.contains("restartPolicy: no"), "got:\n{out}"); // renamed default
    }

    /// The minimal `spec` of one child per group, and the Kind it ends up as
    /// after the load has lowered it.
    ///
    /// **Derived from the table, exhaustively.** The test below walks
    /// `stack_groups()` and fails on a group with no sample here, so the next
    /// Kind that gets a `stack_group` cannot be added without proving that its
    /// children survive `load` — the check that would have caught `NetworkRoute`,
    /// `NetworkAccessRule`, `Service` and `App` being applied by the stack and
    /// unreachable from inside one.
    fn stack_group_sample(group: &str) -> Option<(&'static str, &'static str)> {
        Some(match group {
            "runtimePolicies" => ("{ denyPrivileged: true }", "RuntimePolicy"),
            "secrets" => ("{ stringData: { K: v } }", "Secret"),
            "configs" => ("{ data: { K: v } }", "Config"),
            "ipAddresses" => ("{ address: 198.51.100.42, pool: edge }", "IPAddress"),
            "networks" => ("{ driver: bridge }", "Network"),
            "networkRoutes" => ("{ from: a, to: b }", "NetworkRoute"),
            "networkZones" => ("{ vnets: [{ name: prod }] }", "NetworkZone"),
            "storagePools" => ("{ alertPct: 85 }", "StoragePool"),
            "volumes" => ("{}", "Volume"),
            // `run: echo ok` and not `run: true`: in YAML the bare `true` is
            // the BOOLEAN, and the step would fail to parse as a command.
            "pipelines" => (
                "{ mode: native, source: { url: 'file:///srv/x', ref: refs/heads/main }, \
steps: [{ name: t, run: echo ok }], propose: { to: GitOpsSource/local } }",
                "Pipeline",
            ),
            // ADR-0141 F1: the minimum a ComputePlacement accepts. Every
            // refusal `validate` carries is deliberately NOT exercised here —
            // this test asks only that a child survives `load` from inside a
            // `kind: Stack`, and the refusals have their own tests.
            "computePlacements" => (
                "{ target: { kind: Pod, manifestRef: ./pod.yaml }, destinations: { kubeconfigContexts: [prod-ao] }, policy: { residency: { continent: AF, allowedCountries: [AO] }, strategy: MostHeadroom } }",
                "ComputePlacement",
            ),
            // Renamed to `Bucket` by the catalog v1 (ADR-0086 D3); the group key
            // stays `objectStorages` but the Kind that survives the load is the
            // new canonical spelling.
            "objectStorages" => ("{ backend: cephRgw, bucket: media }", "Bucket"),
            "images" => ("{ pull: alpine }", "Image"),
            "apps" => ("{ source: ., image: shop }", "App"),
            "vms" => ("{ disk: base }", "VirtualMachine"),
            "systemContainers" => ("{ image: alpine:3.20 }", "SystemContainer"),
            "containers" => ("{ image: nginx }", "Container"),
            "pods" => ("{ containers: [{ name: a, image: nginx }] }", "Pod"),
            // Lowers to its Pod instances, so a `Pod` is what survives the load.
            "applications" => (
                "{ replicas: 2, containers: [{ name: a, image: nginx }] }",
                "Pod",
            ),
            // Lowers 1:1 to a `Pod` of the same name (restartPolicy defaulted).
            "jobs" => ("{ containers: [{ name: a, image: nginx }] }", "Pod"),
            "services" => (
                "{ selector: { matchLabels: { app: web } }, port: 80 }",
                "Service",
            ),
            "ipPools" => ("{ addresses: [203.0.113.10] }", "IPPool"),
            "snapshots" => ("{ targetKind: Volume, targetName: data }", "Snapshot"),
            "ingress" => ("{ rules: [] }", "Ingress"),
            "firewallPolicies" => ("{ target: c, direction: egress }", "NetworkPolicy"),
            "networkAccessRules" => (
                "{ target: c, direction: ingress, port: '80' }",
                "NetworkAccessRule",
            ),
            // Renamed to `Router` by the catalog v1 (ADR-0086 D3); group key kept.
            "networkGateways" => ("{ provider: opnsense }", "Router"),
            "httpRoutes" => ("{ rules: [] }", "HTTPRoute"),
            "gateways" => ("{ provider: pinggy, localPort: 80 }", "Gateway"),
            "gitopsSources" => (
                "{ source: { url: 'file:///srv/infra.git' } }",
                "GitOpsSource",
            ),
            // Lowered on the way out: a Workload into the Kind its `type` names,
            // a Dependency into the NetworkPolicy that carries its allow.
            "workloads" => (
                "{ type: container, container: { image: nginx } }",
                "Container",
            ),
            "dependencies" => ("{ from: c, to: c }", "NetworkPolicy"),
            _ => return None,
        })
    }

    /// Every group the table declares must expand into a child that survives
    /// `load` and ends up as the Kind it is meant to. One document with ALL of
    /// them at once, so a group that only works alone is caught too.
    #[test]
    fn every_stack_group_loads() {
        let mut body = String::new();
        let mut expected: Vec<(&str, &str)> = Vec::new();
        for (group, kind) in super::super::kinds::stack_groups() {
            let (spec, lands_as) = stack_group_sample(group).unwrap_or_else(|| {
                panic!("group '{group}' ({kind}) has no sample in stack_group_sample")
            });
            body.push_str(&format!(
                "  {group}: [{{ name: x-{group}, spec: {spec} }}]\n"
            ));
            expected.push((group, lands_as));
        }
        let yaml = format!(
            "apiVersion: core.delonix.io/v1alpha1\nkind: Stack\n\
             metadata:\n  name: all\n  namespace: prod\nspec:\n{body}"
        );
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-stack-all.yaml");
        std::fs::write(&p, yaml).unwrap();
        let docs = load(&p);
        let docs = docs.unwrap();
        for (group, lands_as) in expected {
            // By NAME as well as by Kind: `workloads` lands as a Container and so
            // does `containers`, and a check on the Kind alone passed with the
            // Workload lowering removed. (A Dependency is folded by target into a
            // policy of its own name, and an Application lowers to `<name>-<i>`
            // Pod INSTANCES, so those two can only be checked by Kind.)
            let name = format!("x-{group}");
            let renamed = group == "dependencies" || group == "applications";
            assert!(
                docs.iter()
                    .any(|d| d.kind == lands_as && (renamed || d.metadata.name == name)),
                "group '{group}' produced no {lands_as}: {:?}",
                docs.iter().map(|d| d.kind.as_str()).collect::<Vec<_>>()
            );
        }
        // The Stack itself dissolved, and the removed groups stay removed.
        assert!(!docs.iter().any(|d| d.kind == "Stack"));
        for g in ["storage", "shareVolumes", "egress"] {
            assert!(!stack_spec_fields().contains(&g), "{g} ainda aceite");
        }
    }

    /// `tunnels:` is the old spelling of `gateways:` and keeps loading — in
    /// silence, because a rename does not change what the document means — and a
    /// manifest mid-migration may carry both, so they add up instead of the
    /// second one winning.
    #[test]
    fn the_old_tunnels_key_still_loads_and_adds_to_gateways() {
        let yaml = "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  tunnels: [{ name: old, spec: { provider: pinggy, localPort: 80 } }]
  gateways: [{ name: new, spec: { provider: pinggy, localPort: 81 } }]
";
        let docs = load_str(yaml, "t").unwrap();
        let names: Vec<_> = docs
            .iter()
            .filter(|d| d.kind == "Gateway")
            .map(|d| d.metadata.name.as_str())
            .collect();
        assert_eq!(names, ["new", "old"]);
    }

    /// A `workloads:` child is lowered like a top-level Workload — a Stack's
    /// children never pass through the loop that does it, so without the
    /// explicit step this would leave a `kind: Workload` no handler claims.
    #[test]
    fn a_workload_inside_a_stack_is_lowered() {
        let yaml = "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  workloads:
    - name: w
      spec: { type: container, container: { image: nginx } }
";
        let docs = load_str(yaml, "t").unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].kind, "Container");
        assert_eq!(docs[0].metadata.namespace.as_deref(), Some("prod"));
    }

    /// A Service selects by the labels on the workloads, so a container inside a
    /// Stack has to be able to carry them: an item's `labels:`/`annotations:`
    /// land in the child's metadata, where `container::apply` reads them.
    #[test]
    fn a_stack_item_carries_its_metadata_labels() {
        let yaml = "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  containers:
    - name: web
      labels: { app: web }
      annotations: { note: front }
      spec: { image: nginx }
";
        let docs = load_str(yaml, "t").unwrap();
        assert_eq!(
            docs[0].metadata.labels.get("app").map(String::as_str),
            Some("web")
        );
        assert_eq!(
            docs[0].metadata.annotations.get("note").map(String::as_str),
            Some("front")
        );
    }

    /// The published example says which groups exist, and it is the first place a
    /// person looks. It listed four fewer than the engine accepted — and named
    /// the Kinds `Storage`/`ShareVolume`/`Tunnel` that no longer exist — because
    /// nothing tied the sentence to the table. Now a group missing from the
    /// example fails here.
    #[test]
    fn the_stack_example_names_every_group() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/core/stack.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        for (group, kind) in super::super::kinds::stack_groups() {
            assert!(
                text.contains(group),
                "examples/core/stack.yaml never mentions '{group}'"
            );
            // A deprecated Kind is named in the header's table and never
            // written: the file everyone copies teaches what replaces it
            // (ADR-0123, Consequences).
            let sunset = super::super::kinds::facts(kind)
                .is_some_and(|f| matches!(f.form, super::super::kinds::Form::Sunset(_)));
            assert!(
                !(sunset && text.contains(&format!("\n  {group}:"))),
                "examples/core/stack.yaml writes the group '{group}', whose Kind is deprecated"
            );
        }
        for (old, _) in super::super::kinds::STACK_GROUP_ALIASES {
            assert!(
                text.contains(old),
                "examples/core/stack.yaml never mentions the old '{old}'"
            );
        }
        // And the example must itself load: it is the file everyone copies.
        load_str(&text, "examples/core/stack.yaml").unwrap();
    }

    #[test]
    fn stack_expands_into_child_docs_in_order() {
        let yaml = "\
apiVersion: delonix.io/v1
kind: Stack
metadata:
  name: myapp
  namespace: prod
spec:
  networks:
    - name: web-net
      spec: { driver: bridge }
  containers:
    - name: web
      spec: { image: nginx }
    - name: db
      namespace: data
      spec: { image: postgres }
";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("delonix-stack.yaml");
        std::fs::write(&p, yaml).unwrap();
        let docs = load(&p).unwrap();
        // The Stack itself is gone; children present, in dependency order.
        assert!(!docs.iter().any(|d| d.kind == "Stack"));
        assert_eq!(docs.len(), 3);
        assert_eq!(docs[0].kind, "Network");
        assert_eq!(docs[0].metadata.name, "web-net");
        assert_eq!(docs[0].metadata.namespace.as_deref(), Some("prod")); // inherited
        assert_eq!(docs[1].kind, "Container");
        assert_eq!(docs[1].metadata.name, "web");
        assert_eq!(docs[2].kind, "Container");
        assert_eq!(docs[2].metadata.name, "db");
        assert_eq!(docs[2].metadata.namespace.as_deref(), Some("data")); // per-item override
    }

    #[test]
    fn storage_with_no_type_or_an_unknown_type_is_refused() {
        for spec in [
            "{ server: nas, share: x }",
            "{ type: gluster, server: nas, share: x }",
        ] {
            let mut doc: ManifestDoc = serde_yaml::from_str(&format!(
                "apiVersion: delonix.io/v1\nkind: Storage\nmetadata: {{ name: b }}\nspec: {spec}\n"
            ))
            .unwrap();
            assert!(lower_legacy_kind(&mut doc).is_err(), "accepted: {spec}");
        }
    }
}

#[cfg(test)]
mod document_level_unknown_fields {
    use super::*;

    /// What the loader counted while reading `text`, as the thread sees it.
    ///
    /// Through `load_str`, the real path, and not the check in isolation: the
    /// check now runs only for a document that deserialized, so calling it
    /// directly would prove something the loader does not do.
    ///
    /// The thread-local list and not `unknown_field_warnings()`: that counter is
    /// a process-wide atomic, and the suite runs these in parallel with every
    /// other test that loads a manifest.
    fn counted(text: &str) -> Vec<String> {
        let before = thread_unknown_len();
        let _ = load_str(text, "test.yaml");
        THREAD_UNKNOWN.with(|c| c.borrow().iter().skip(before).cloned().collect())
    }

    const CLEAN: &str = "apiVersion: core.delonix.io/v1beta1\nkind: Secret\nmetadata:\n  name: s1\n  namespace: n\n  labels:\n    a: b\n  annotations:\n    c: d\nspec:\n  stringData:\n    k: v\n";

    #[test]
    fn every_key_the_engine_reads_is_accepted() {
        assert!(
            counted(CLEAN).is_empty(),
            "a clean document counted a field"
        );
    }

    #[test]
    fn a_typo_in_metadata_is_counted_by_name_and_place() {
        let got = counted(
            "apiVersion: core.delonix.io/v1beta1\nkind: Secret\nmetadata:\n  name: s1\n  labells:\n    a: b\nspec:\n  stringData:\n    k: v\n",
        );
        assert_eq!(got, vec!["Secret 's1' metadata.labells".to_string()]);
    }

    #[test]
    fn a_typo_at_the_top_of_the_document_is_counted() {
        let got = counted(
            "apiVersion: core.delonix.io/v1beta1\nkind: Secret\nmetadata:\n  name: s1\nspeec: 1\nspec:\n  stringData:\n    k: v\n",
        );
        assert_eq!(got, vec!["Secret 's1' speec (top level)".to_string()]);
    }

    /// The defect this exists for, stated as the comparison that showed it: the
    /// same word misspelt one level down was already refused, and in `metadata`
    /// it was not.
    #[test]
    fn metadata_and_spec_now_agree_that_a_typo_is_a_typo() {
        let meta = counted(
            "apiVersion: core.delonix.io/v1beta1\nkind: Secret\nmetadata:\n  name: s1\n  labells: {}\nspec:\n  stringData:\n    k: v\n",
        );
        assert_eq!(meta.len(), 1, "a typo in metadata must count exactly once");
    }

    /// A document the loader cannot read is reported BY the loader, with the
    /// line and column serde gives it. Three Grafana provisioning files under
    /// `examples/_labs` carry `apiVersion: 1` and no `kind`; «missing field
    /// `kind`» is the message that helps, and a warning about `datasources` in
    /// front of it is noise.
    ///
    /// This is also what keeps the loader's fuzz campaign cheap: every mutated
    /// input that was never going to load used to print warnings on the way to
    /// being rejected, and that cost 600x.
    #[test]
    fn a_document_the_loader_rejects_counts_nothing() {
        assert!(counted("apiVersion: 1\ndatasources:\n  - name: loki\n").is_empty());
        assert!(counted("- a\n- b\n").is_empty());
        assert!(counted("null\n").is_empty());
        assert!(counted("{{{{ not yaml\n").is_empty());
    }

    /// Several documents in one file are each checked.
    #[test]
    fn every_document_of_a_multi_document_file_is_checked() {
        let text = format!(
            "{CLEAN}---\napiVersion: core.delonix.io/v1beta1\nkind: Secret\nmetadata:\n  name: s2\n  labells: {{}}\nspec:\n  stringData:\n    k: v\n"
        );
        assert_eq!(
            counted(&text),
            vec!["Secret 's2' metadata.labells".to_string()]
        );
    }

    /// The whole published example tree, as the measure: this check must not
    /// flag a single field the engine already accepts.
    ///
    /// Through `load_lenient`, so a `kind: Stack` resolves the files it names
    /// against its own folder, as it does in use.
    #[test]
    fn no_published_example_is_flagged() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("repository root")
            .join("examples");
        // Files, not documents: 49 YAML files under `examples/` on 2026-12-17,
        // holding 163 documents between them. The floor only has to catch a
        // walk that silently found nothing.
        let mut seen = 0usize;
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if !matches!(
                    p.extension().and_then(|x| x.to_str()),
                    Some("yaml") | Some("yml")
                ) {
                    continue;
                }
                let before = thread_unknown_len();
                let _ = load_lenient(&p);
                let got: Vec<String> =
                    THREAD_UNKNOWN.with(|c| c.borrow().iter().skip(before).cloned().collect());
                let flagged: Vec<&String> = got
                    .iter()
                    .filter(|g| g.contains("(top level)") || g.contains("metadata."))
                    .collect();
                assert!(flagged.is_empty(), "{}: {flagged:?}", p.display());
                seen += 1;
            }
        }
        assert!(seen >= 40, "only {seen} example files were read");
    }
}
