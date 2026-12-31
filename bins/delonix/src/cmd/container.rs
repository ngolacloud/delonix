//! `delonix container` — container lifecycle (run/ps/stop/rm/exec/logs).

use super::kinds as k;
use std::path::PathBuf;

use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;
use delonix_compute::{Container, Health, HealthConfig, HealthState};
use delonix_linux::{self as runtime};
use delonix_model::records::Status;
use delonix_model::{Error, Result};
use delonix_node::generate_id;
use delonix_oci::ImageStore;
use delonix_sdn::infra;
use delonix_state::Store;
use serde::{Deserialize, Serialize};

use super::manifest::{self, ManifestDoc};
use super::output;
use super::util::{container_writable_dir, find, open_stores, resolve_or_pull};
use delonix_sdn::run_network::{publish_with_retry, stop_ports, unpublish_ports};

/// `spec` for `kind: Container` — mirrors `ContainerCmd::Run` (minus `name`,
/// which comes from `metadata.name`). **`detach` defaults to `true`** (unlike the
/// CLI, where the default is `false`): an `apply`/`stack apply` run in the
/// foreground would block waiting for the process to exit — dangerous for a
/// declarative command. Pass `detach: false` explicitly in the YAML if you want
/// the synchronous behavior of the interactive `run`.
/// Manifest mirror of [`delonix_compute::CgroupParent`].
///
/// It exists here, and not next to the `Container` record in `delonix-compute`, for two
/// reasons: the record stays free of `schemars` (the manifest schema is a concern of this binary, not of
/// the domain types), and the manifest speaks camelCase (`memoryMax`) while the
/// persisted `Container` keeps its own field names. One conversion at the boundary is
/// cheaper than either a new dependency on the record or a rename that breaks stored records.
#[derive(Debug, Deserialize, Serialize, Clone, schemars::JsonSchema)]
pub(crate) struct SpecCgroupParent {
    /// Group directory name — a single, safe path segment.
    pub(crate) name: String,
    /// Aggregate memory ceiling for the whole group (e.g. `1073741824`).
    #[serde(default, rename = "memoryMax", skip_serializing_if = "Option::is_none")]
    pub(crate) memory_max: Option<String>,
    /// Aggregate CPU in cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpus: Option<String>,
    /// Aggregate process ceiling.
    #[serde(default, rename = "pidsMax", skip_serializing_if = "Option::is_none")]
    pub(crate) pids_max: Option<String>,
}

impl From<SpecCgroupParent> for delonix_compute::CgroupParent {
    fn from(s: SpecCgroupParent) -> Self {
        delonix_compute::CgroupParent {
            name: s.name,
            memory_max: s.memory_max,
            cpus: s.cpus,
            pids_max: s.pids_max,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct ContainerSpec {
    pub(crate) image: String,
    #[serde(default = "default_true")]
    pub(crate) detach: bool,
    // `default_net_private` and not `default_net`: the same default the
    // imperative `run` has. See that function for the why.
    #[serde(default = "default_net_private")]
    network: String,
    /// HTTP port to auto-register in the L7 proxy (internal FQDN). See `--expose`.
    #[serde(default)]
    expose: Option<u16>,
    #[serde(default)]
    pub(crate) volumes: Vec<String>,
    #[serde(default)]
    pub(crate) ports: Vec<String>,
    #[serde(default)]
    pub(crate) privileged: bool,
    #[serde(default)]
    pub(crate) env: Vec<String>,
    #[serde(default)]
    pub(crate) command: Vec<String>,
    /// `no` (default) | `on-failure[:max]` | `always` | `unless-stopped` —
    /// a detached supervisor becomes the container's parent and restarts it (see
    /// `run_supervised`). This is what makes a manifest resilient. Canonical
    /// field name is `restartPolicy` (uniform with `kind: VirtualMachine`); the legacy
    /// `restart` stays accepted so existing manifests don't break.
    ///
    /// Published as a `pattern` and not an `enum`: `on-failure` takes a
    /// `:max`, so no finite list can express the field. Kept in step with
    /// `parse_restart_policy`, which is what enforces it, by
    /// `the_published_restart_policy_pattern_agrees_with_the_parser`.
    #[serde(
        rename = "restartPolicy",
        alias = "restart",
        default = "default_restart"
    )]
    #[schemars(extend("pattern" = RESTART_POLICY_PATTERN))]
    pub(crate) restart: String,
    // ---- parity with `container run` (all optional, k8s-style camelCase) ----
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    entrypoint: Option<String>,
    #[serde(default)]
    devices: Vec<String>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default, rename = "envFile")]
    env_file: Vec<String>,
    #[serde(default)]
    memory: Option<String>,
    #[serde(default)]
    cpus: Option<String>,
    #[serde(default, rename = "cpuWeight")]
    cpu_weight: Option<String>,
    #[serde(default)]
    cpuset: Option<String>,
    /// Intermediate cgroup shared by a GROUP of containers, with its own aggregate
    /// ceiling — the only way to bound what N containers hold TOGETHER (see
    /// `delonix_compute::CgroupParent`).
    #[serde(default, rename = "cgroupParent")]
    cgroup_parent: Option<SpecCgroupParent>,
    #[serde(default, rename = "ioWeight")]
    io_weight: Option<String>,
    #[serde(default, rename = "readOnly")]
    read_only: bool,
    #[serde(default, rename = "capAdd")]
    cap_add: Vec<String>,
    #[serde(default, rename = "capDrop")]
    cap_drop: Vec<String>,
    #[serde(default, rename = "securityOpt")]
    security_opt: Vec<String>,
    #[serde(default)]
    apparmor: Option<String>,
    #[serde(default)]
    selinux: Option<String>,
    #[serde(default)]
    userns: bool,
    #[serde(default, rename = "hostPid")]
    host_pid: bool,
    #[serde(default, rename = "hostIpc")]
    host_ipc: bool,
    #[serde(default)]
    detect: bool,
    #[serde(default)]
    secret: Vec<String>,
    #[serde(default, rename = "secretFiles")]
    secret_files: bool,
    #[serde(default)]
    config: Vec<String>,
    #[serde(default, rename = "configFiles")]
    config_files: bool,
    #[serde(default)]
    tmpfs: Vec<String>,
    #[serde(default)]
    ulimit: Vec<String>,
    #[serde(default)]
    sysctl: Vec<String>,
    #[serde(default)]
    gpus: Option<String>,
    #[serde(default, rename = "networkAlias")]
    network_alias: Vec<String>,
    #[serde(default, rename = "addHost")]
    add_host: Vec<String>,
    #[serde(default)]
    knows: Vec<String>,
    #[serde(default, rename = "netBps")]
    net_bps: Option<String>,
    #[serde(default, rename = "netBurst")]
    net_burst: Option<String>,
    #[serde(default, rename = "logDriver")]
    log_driver: Option<String>,
    /// The service's login (ADR-0048 D4): a user and a REFERENCE to a
    /// `kind: Secret` key, never the value. Shown by `container ls
    /// --credentials`; the value only under `--reveal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) credentials: Option<delonix_compute::credentials::CredentialsSpec>,
}

// ---------------------------------------------------------------------------
// Declarative reconciliation — the comparable form of a container
// ---------------------------------------------------------------------------

/// The container fields the reconciler compares, and NOTHING else.
///
/// The set is deliberately conservative, because the failure mode of getting it
/// wrong is worse than the gap of leaving a field out: a field whose two sides
/// normalize differently shows as a difference on EVERY plan, forever, and a
/// plan that always reports drift is worth less than no plan at all. Each entry
/// below has a test proving that an unchanged manifest yields no diff.
///
/// **Deliberately NOT compared, with the reason** (documented, never silent —
/// `stack plan` prints this list on request):
///
/// - `env` — the record holds the IMAGE's environment merged with the user's
///   (`c.env = img.config.env` then the `-e` values appended). Comparing it
///   against `spec.env` would report every image variable as an addition.
/// - `command` / `entrypoint` — `compose_command` folds the image's
///   ENTRYPOINT/CMD into the stored command, so the record is not what the
///   manifest said even when nothing changed.
/// - `user` — the manifest says `app`, the record stores the resolved
///   `run_uid`/`run_gid`; mapping back needs the image's `/etc/passwd`.
/// - `labels` — the engine adds its own (`delonix.io/stack`, pod membership,
///   compose project), so the record is a superset by construction.
///
/// These are gaps in coverage, not in honesty: an `image` change is caught, and
/// that is the change that matters most. Closing them means normalizing both
/// sides through the same function, which is its own piece of work.
pub(crate) const RECONCILED_CONTAINER_FIELDS: &[&str] = &[
    "image",
    "ports",
    "volumes",
    "memory",
    "cpus",
    "privileged",
    "restartPolicy",
    "network",
    "hostname",
    // These two were in `hot_fields(k::CONTAINER)` and in `converge`, and NOT
    // here — so `diff_fields` (which iterates desired ∪ actual ∪ last) never saw
    // the key, the two `converge` arms were unreachable, and changing `netBps`
    // in an applied manifest was a no-op that `stack plan` reported as «no
    // changes» with `--detailed-exitcode` 0. A drift gate in CI passed over real
    // drift. Found in adversarial review; `hot_fields_are_a_subset_of_the_compared`
    // now makes the three lists impossible to leave disagreeing.
    "netBps",
    "netBurst",
    // The declared login reference (ADR-0048 D4). Bookkeeping on the record,
    // so it converges hot: changing it never touches the process.
    "credentials",
];

/// The fields the manifest declares and the reconciler does NOT compare — named,
/// on a container that already exists, instead of silently discarded.
///
/// **The sibling of `vm::unconverged_fields_condition`, with the same measurement
/// behind it.** A `kind: Container` accepts 43 spec fields and
/// `RECONCILED_CONTAINER_FIELDS` has eleven. On a container that does not yet
/// exist that is harmless — creation applies the whole spec. On a container that
/// IS RUNNING it was a mute discard: changing `env`, `user`, `capAdd`, `readOnly`,
/// `securityOpt`, `sysctl`, `devices` or `command` in an applied manifest gave
/// `Summary: no changes` and `--detailed-exitcode` **0**, i.e. a drift gate green
/// in CI over real drift. It is the structural defect that v0.47.0 existed to
/// close, still alive in the most-used Kind — and the `netBps`/`netBurst` comment
/// above shows the house has already paid this class once.
///
/// **Naming is not converging, and the difference is deliberate.** Converging
/// `capAdd` or `readOnly` forces recreating the container, which is a capability
/// with its own design (and the `-/+` is fail-closed, requires `--replace`);
/// saying it is not converged costs one sentence. The engine delivers honesty
/// first — the same order the `Vm` followed.
///
/// **Derived from `RECONCILED_CONTAINER_FIELDS`, never a second list.** A field
/// added to the compared set leaves this warning on its own. Two lists that have
/// to agree is how this repo already broke `CONVERGING_KINDS` once.
///
/// **Compared against what was declared at creation, not just listed.** Listing
/// every declared field on every existing container said «NOT applied» right
/// after a `--replace` had applied them all, and named `command` beside an
/// edited `env` it had nothing to do with (measured 2026-10-02). A container
/// created by a stack apply carries [`super::conditions::CREATED_SPEC`]; the
/// manifest compared against it names only what changed since, and says
/// nothing when nothing did. Without the record (created by hand or by an older
/// version) the fields are named as unverifiable, which is what they are.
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
            "changed since it was created and NOT applied to the existing container: {fields} — the reconciler compares only {compared}. Recreate it (`--replace Container/{name}`) or change it with `container update` where that field is hot",
            f,
        ),
        Uncompared::Unverifiable(f) => (
            "FieldsUnverifiable",
            "declared and not verifiable on an existing container: {fields} — it carries no record of the spec it was created with (created by hand, or by an older version), and the reconciler compares only {compared}. Recreate it (`--replace Container/{name}`) to be sure, or change it with `container update` where that field is hot",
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
                ("compared", &RECONCILED_CONTAINER_FIELDS.join(", ")),
                ("name", &doc.metadata.name),
            ],
        ),
    ))
}

/// The legacy spellings of compared fields. `restart:` IS `restartPolicy`, and
/// the warning used to list it as not compared.
const CONTAINER_FIELD_ALIASES: &[(&str, &str)] = &[("restart", "restartPolicy")];

/// The declared values of the fields [`RECONCILED_CONTAINER_FIELDS`] leaves
/// out. `detach` is not resource state but the creator's invocation mode — a
/// running container does not «have» a detach to diverge, and listing it would
/// make EVERY manifest warn.
///
/// The values are compared with the defaults filled in (the same
/// `spec_with_defaults` the `--dry-run` renders), so the manifest the user
/// wrote and the rendered one `stack rollback` replays are one declaration.
fn declared_uncompared(doc: &ManifestDoc) -> super::conditions::Declared {
    let filled = if doc.spec.get("containers").is_some() {
        pod_spec_with_defaults(doc)
    } else {
        spec_with_defaults(doc)
    }
    .unwrap_or_else(|_| doc.spec.clone());
    super::conditions::Declared::of(
        &doc.spec,
        &filled,
        RECONCILED_CONTAINER_FIELDS,
        CONTAINER_FIELD_ALIASES,
        &["detach"],
    )
}

/// What to record as [`super::conditions::CREATED_SPEC`] when a stack apply
/// creates this container. `None` for the Pod-shaped form (`spec.containers[]`):
/// its one top-level key holds compared fields too (a live `memory` update
/// would read as a change), so it is never recorded and stays unverifiable.
pub(crate) fn created_spec_of(
    doc: &ManifestDoc,
) -> Option<std::collections::BTreeMap<String, String>> {
    if doc.spec.get("containers").is_some() {
        return None;
    }
    Some(declared_uncompared(doc).values)
}

/// Every container's [`super::conditions::CREATED_SPEC`], by name — read once
/// per plan, not once per container.
pub(crate) fn created_specs(
) -> Result<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>> {
    let (_, store) = open_stores()?;
    Ok(store
        .list()?
        .into_iter()
        .filter_map(|c| {
            let raw = c.annotations.get(super::conditions::CREATED_SPEC)?;
            Some((
                manifest::scoped_plan_name(&c.namespace, &c.name),
                super::reconcile::decode_last_applied(raw)?,
            ))
        })
        .collect())
}

/// Renders a persisted [`Mount`] back into the `source:/target[:ro]` form the
/// manifest uses, so the two sides of a diff are comparable.
///
/// Cannot use `VolumeStore::resolve_spec` for this: that function **creates the
/// volume on demand** (Docker semantics, and correct there), and `plan` is
/// read-only — computing a plan must never bring a resource into existence.
/// So the mapping is done here, in the opposite direction and without I/O.
///
/// A named volume lives at `<root>/volumes/<name>/_data`; anything else is a
/// bind and keeps its host path.
pub(crate) fn mount_to_spec(m: &delonix_compute::Mount, volumes_root: &std::path::Path) -> String {
    let source = std::path::Path::new(&m.source)
        .strip_prefix(volumes_root)
        .ok()
        .and_then(|rest| {
            // `<name>/_data` — and only that shape, so a bind that merely
            // happens to sit under the volumes root is not mistaken for a
            // named volume.
            let mut it = rest.components();
            let name = it.next()?.as_os_str().to_str()?.to_string();
            match it.next()?.as_os_str().to_str()? {
                "_data" if it.next().is_none() => Some(name),
                _ => None,
            }
        })
        .unwrap_or_else(|| m.source.clone());
    let ro = if m.readonly { ":ro" } else { "" };
    format!("{source}:{}{ro}", m.target)
}

/// The manifest side of the same form. Binds are canonicalized (read-only, and
/// it is what the engine stores) so `./data` and `/abs/data` compare equal;
/// a path that does not exist yet keeps its literal spelling rather than
/// failing — the container does not exist yet either, so the diff is moot.
fn volume_spec_key(spec: &str) -> String {
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.len() < 2 {
        return spec.to_string();
    }
    let (src, target) = (parts[0], parts[1]);
    let ro = if parts.get(2) == Some(&"ro") {
        ":ro"
    } else {
        ""
    };
    let src = if src.starts_with('/') || src.starts_with('.') {
        std::fs::canonicalize(src)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| src.to_string())
    } else {
        src.to_string()
    };
    format!("{src}:{target}{ro}")
}

/// A `Vec<String>` rendered as one comparable value. Sorted, because the ORDER
/// of ports and volumes carries no meaning — leaving it unsorted would report a
/// reordered manifest as a change and, worse, as a `Replace`.
fn list_key(mut items: Vec<String>) -> String {
    items.sort();
    items.join(",")
}

/// Publish specs in the one shape both sides of a diff can be compared in: ranges
/// expanded and the host bind address made explicit.
///
/// One function for `desired` and `actual` on purpose. Two copies of this
/// normalization are how the two sides start disagreeing, and the symptom is the
/// worst kind — eternal drift on a field whose change plans a `Replace`, which for
/// a container means destroying and recreating it. A spec the parser refuses is
/// left verbatim rather than dropped: it has to reach the apply, which is where it
/// gets its error, instead of vanishing from the plan.
fn comparable_ports(ports: &[String]) -> Vec<String> {
    ports
        .iter()
        .flat_map(|p| delonix_sdn::expand_publish_range(p).unwrap_or_else(|_| vec![p.clone()]))
        .map(|p| delonix_sdn::normalize_publish_spec(&p).unwrap_or(p))
        .collect()
}

/// What the manifest asks for, in comparable form.
pub(crate) fn desired_container_fields(
    spec: &ContainerSpec,
) -> std::collections::BTreeMap<String, String> {
    let mut f = std::collections::BTreeMap::new();
    f.insert("image".into(), spec.image.clone());
    // Ranges are expanded at the boundary by `run`, so the record holds
    // single ports; expand here too or `8000-8001:80-81` would diff against
    // its own expansion forever. The bind address is written into the record by
    // the same boundary pass, so it is resolved here for the same reason — a
    // manifest saying `8080:80` against a record saying `127.0.0.1:8080:80/tcp`
    // would be eternal drift, and a `Replace` of a container at that.
    f.insert("ports".into(), list_key(comparable_ports(&spec.ports)));
    f.insert(
        "volumes".into(),
        list_key(spec.volumes.iter().map(|v| volume_spec_key(v)).collect()),
    );
    // Undeclared limits are DERIVED (a quarter of the engine's budget), never
    // absent — so the desired state matches what `cmd_run` will really apply.
    // These two used to be `"max"`/`"1.0"`; a literal here and a derived value
    // there would make every such container read as drifted forever.
    f.insert(
        "memory".into(),
        spec.memory
            .clone()
            .unwrap_or_else(runtime::default_memory_max),
    );
    f.insert("cpus".into(), runtime::resolve_cpus(spec.cpus.as_deref()));
    f.insert("privileged".into(), spec.privileged.to_string());
    f.insert("restartPolicy".into(), spec.restart.clone());
    f.insert("network".into(), spec.network.clone());
    if let Some(h) = &spec.hostname {
        f.insert("hostname".into(), h.clone());
    }
    // Only emitted when the manifest names them: an absent `netBps` means "no
    // shaping asked for", not "shaping of zero", and emitting a default here
    // would report drift on every plan for every container that never used it.
    if let Some(b) = &spec.net_bps {
        f.insert("netBps".into(), b.clone());
    }
    if let Some(b) = &spec.net_burst {
        f.insert("netBurst".into(), b.clone());
    }
    // Validated when the spec was read (`container_spec_of`), so only encoded here.
    if let Some(c) = &spec.credentials {
        f.insert(
            super::credentials::FIELD.into(),
            super::credentials::encode(c),
        );
    }
    f
}

/// The same comparable form, built from the already-normalized [`RunOpts`].
///
/// Used by the Pod-shaped `kind: Container` (`spec.containers[]`), which reaches
/// `RunOpts` through `pod_to_run_opts` — the very function the apply path calls.
/// Deriving the diff from the same normalization is what stops the two manifest
/// shapes from disagreeing about what they asked for.
fn desired_fields_from_run_opts(o: &RunOpts) -> std::collections::BTreeMap<String, String> {
    let mut f = std::collections::BTreeMap::new();
    f.insert("image".into(), o.image.clone());
    f.insert("ports".into(), list_key(comparable_ports(&o.ports)));
    f.insert(
        "volumes".into(),
        list_key(o.volumes.iter().map(|v| volume_spec_key(v)).collect()),
    );
    f.insert(
        "memory".into(),
        o.memory.clone().unwrap_or_else(runtime::default_memory_max),
    );
    f.insert("cpus".into(), runtime::resolve_cpus(o.cpus.as_deref()));
    f.insert("privileged".into(), o.privileged.to_string());
    f.insert("restartPolicy".into(), o.restart.clone());
    f.insert("network".into(), o.net.clone());
    if let Some(h) = &o.hostname {
        f.insert("hostname".into(), h.clone());
    }
    f
}

/// What the machine actually has, in the same comparable form.
pub(crate) fn actual_container_fields(
    c: &delonix_compute::Container,
    volumes_root: &std::path::Path,
) -> std::collections::BTreeMap<String, String> {
    let mut f = std::collections::BTreeMap::new();
    f.insert("image".into(), c.image.clone());
    // Normalized on READ as well, so a record written before the address was
    // persisted (a legacy `8080:80`) still compares against a normalized manifest
    // instead of reading as drift on every plan forever.
    f.insert("ports".into(), list_key(comparable_ports(&c.ports)));
    f.insert(
        "volumes".into(),
        list_key(
            c.mounts
                .iter()
                .map(|m| mount_to_spec(m, volumes_root))
                .collect(),
        ),
    );
    f.insert("memory".into(), c.memory_max.clone());
    f.insert("cpus".into(), c.cpus.clone());
    f.insert("privileged".into(), c.privileged.to_string());
    f.insert(
        "restartPolicy".into(),
        c.restart_policy.clone().unwrap_or_else(|| "no".into()),
    );
    // `net_mode` records the INTENT (`host`/`none`/`<network>`), which is what
    // the manifest states. `network` alone cannot: it is `None` for both `host`
    // and a degraded attach, a conflation this record already had to fix once.
    f.insert(
        "network".into(),
        c.net_mode
            .clone()
            .or_else(|| c.network.clone())
            .unwrap_or_else(|| "host".into()),
    );
    if let Some(h) = &c.hostname {
        f.insert("hostname".into(), h.clone());
    }
    // Mirrors `desired_container_fields`: absent means no shaping, and the two
    // sides have to agree on that or every unshaped container reports drift.
    if let Some(b) = &c.net_bps {
        f.insert("netBps".into(), b.clone());
    }
    if let Some(b) = &c.net_burst {
        f.insert("netBurst".into(), b.clone());
    }
    // The raw annotation, so the two sides compare the same encoding.
    if let Some(raw) = c.annotations.get(super::credentials::ANNOTATION) {
        f.insert(super::credentials::FIELD.into(), raw.clone());
    }
    f
}

/// Destroys a container so the normal creation path can rebuild it.
///
/// `--force`, deliberately: a resource marked for recreation was ALREADY
/// authorized by the user with `--replace`, and stopping halfway because the
/// container happens to be running would leave the stack in the one state this
/// command exists to avoid — half converged, with the refusal arriving after
/// the destruction of everything before it.
pub(crate) fn remove_for_replace(name: &str) -> Result<()> {
    let (images, store) = open_stores()?;
    cmd_rm(&images, &store, name, true)
}

/// The HOST port of a publish spec, which is what `--publish-rm` takes.
///
/// Three fields means the Docker `hostIp:hostPort:contPort` form, where the host
/// port is the SECOND — taking the first would hand `--publish-rm` an IP
/// address, and the unpublish would silently match nothing. That form is exactly
/// the one the compose path already got wrong once (`127.0.0.1:9000:80` was read
/// as `hostPort:contPort` and published on every interface).
fn host_port_of(spec: &str) -> String {
    let bare = spec.split('/').next().unwrap_or(spec);
    let parts: Vec<&str> = bare.split(':').collect();
    match parts.len() {
        3 => parts[1].to_string(),
        _ => parts.first().unwrap_or(&bare).to_string(),
    }
}

/// Applies the hot part of a plan to a live container — **without changing the
/// PID**.
///
/// Delegates to [`cmd_update`], the very code path `container update` uses, so
/// the declarative and imperative routes cannot drift apart. That function had
/// been in the tree, tested, with a caller, for versions; the declarative side
/// simply never called it, which is why changing a manifest used to do nothing.
///
/// Only fields marked hot in `reconcile::hot_fields` reach here — anything else
/// has already been classified as a `Replace` and refused unless asked for.
pub(crate) fn converge(name: &str, diffs: &[super::reconcile::FieldDiff]) -> Result<()> {
    let (_, store) = open_stores()?;
    let mut o = UpdateOpts::default();
    for d in diffs {
        let (removed, added) = super::reconcile::list_delta(d.from.as_deref(), d.to.as_deref());
        match d.field.as_str() {
            "ports" => {
                // `--publish-rm` takes the HOST port, not the whole spec.
                o.publish_rm.extend(removed.iter().map(|p| host_port_of(p)));
                o.publish_add.extend(added);
            }
            "volumes" => {
                // `--volume-rm` takes the TARGET path inside the container.
                o.volume_rm.extend(
                    removed
                        .iter()
                        .filter_map(|v| v.split(':').nth(1).map(String::from)),
                );
                o.volume_add.extend(added);
            }
            "memory" => o.memory = d.to.clone(),
            "cpus" => o.cpus = d.to.clone(),
            "netBps" => match &d.to {
                Some(v) => o.net_rate = Some(v.clone()),
                // The manifest dropped the cap: clearing it is the revert, and
                // it is a different operation from setting it to some value.
                None => o.net_rate_clear = true,
            },
            "netBurst" => o.net_burst = d.to.clone(),
            // Bookkeeping on the record, written by `stamp` with the rest of
            // what this apply declared — nothing to do to the process.
            "credentials" => {}
            other => {
                return Err(Error::Invalid(format!(
                    "container/{name}: '{other}' does not converge hot — this is a bug in \
                     `reconcile::hot_fields`, which promised something the executor cannot do"
                )))
            }
        }
    }
    // Only bookkeeping changed: there is nothing to apply to the process, and
    // `cmd_update` with nothing in it is not a no-op to rely on.
    if diffs.iter().all(|d| d.field == super::credentials::FIELD) {
        return Ok(());
    }
    cmd_update(&store, name, o)
}

/// Records that this stack owns the container, and what it last applied —
/// and, when this apply CREATED it, what it was created with (`created`).
pub(crate) fn stamp(
    name: &str,
    stack: &str,
    fields: &std::collections::BTreeMap<String, String>,
    created: Option<&std::collections::BTreeMap<String, String>>,
    protected: bool,
) -> Result<()> {
    let (_, store) = open_stores()?;
    let c = find(&store, name)?;
    let created = created.map(super::reconcile::encode_last_applied);
    store.update(&c.id, |cur| {
        cur.labels
            .insert(super::reconcile::STACK_LABEL.into(), stack.to_string());
        if protected {
            cur.labels
                .insert(super::reconcile::PROTECT.into(), "true".into());
        }
        cur.labels
            .insert(super::reconcile::MANAGED_BY.into(), "delonix".into());
        super::reconcile::stamp_annotations(&mut cur.annotations, fields, k::CONTAINER);
        if let Some(created) = &created {
            cur.annotations
                .insert(super::conditions::CREATED_SPEC.into(), created.clone());
        }
        super::credentials::record(&mut cur.annotations, fields);
        true
    })?;
    Ok(())
}

/// What the manifest declares, for the reconciler.
///
/// The Pod-shaped form (`spec.containers[]`) is normalized through the SAME
/// `pod_to_run_opts` the apply path uses, so the two shapes cannot disagree
/// about what they asked for.
pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let fields = if doc.spec.get("containers").is_some() {
        let pod: PodSpec = manifest::spec_of(doc)?;
        let opts = pod_to_run_opts(&doc.metadata.name, doc.metadata.namespace.clone(), pod)?;
        desired_fields_from_run_opts(&opts)
    } else {
        desired_container_fields(&container_spec_of(doc)?)
    };
    Ok(super::reconcile::Desired {
        kind: k::CONTAINER.into(),
        name: manifest::plan_name(doc),
        fields,
        converges: true,
        ownable: true,
    })
}

/// What is on the machine, for the reconciler.
pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    let (_, store) = open_stores()?;
    let volumes_root = super::util::state_root().join("volumes");
    Ok(store
        .list()?
        .into_iter()
        // A pod member is not a `kind: Container` — it belongs to its pod, and
        // listing it here would make every pod member look like an unmanaged
        // container the stack should adopt.
        .filter(|c| c.pod.is_none() && !c.labels.contains_key(super::pod::POD_LABEL))
        .map(|c| super::reconcile::Actual {
            kind: k::CONTAINER.into(),
            name: manifest::scoped_plan_name(&c.namespace, &c.name),
            fields: actual_container_fields(&c, &volumes_root),
            owner: c.labels.get(super::reconcile::STACK_LABEL).cloned(),
            last_applied: c
                .annotations
                .get(super::reconcile::LAST_APPLIED)
                .and_then(|raw| super::reconcile::decode_last_applied(raw)),
            protect: c.labels.contains_key(super::reconcile::PROTECT),
        })
        .collect())
}

/// Names accepted in the `spec` of `kind: Container` (canonical + aliases), for the
/// unknown-fields warning. Kept aligned with `ContainerSpec` by the test
/// `manifest::tests::examples_have_no_unknown_fields`.
pub(crate) const CONTAINER_SPEC_FIELDS: &[&str] = &[
    "image",
    "detach",
    "network",
    "volumes",
    "ports",
    "privileged",
    "env",
    "command",
    "restartPolicy",
    "restart",
    "hostname",
    "user",
    "entrypoint",
    "devices",
    "labels",
    "envFile",
    "memory",
    "cpus",
    "cpuWeight",
    "cpuset",
    "cgroupParent",
    "ioWeight",
    "readOnly",
    "capAdd",
    "capDrop",
    "securityOpt",
    "apparmor",
    "selinux",
    "userns",
    "hostPid",
    "hostIpc",
    "detect",
    "secret",
    "secretFiles",
    "config",
    "configFiles",
    "tmpfs",
    "ulimit",
    "sysctl",
    "gpus",
    "networkAlias",
    "knows",
    "netBps",
    "netBurst",
    "logDriver",
    "expose",
    "addHost",
    "credentials",
    // Grouped-form-only keys (see `normalize_container_spec`) — `network`
    // and `env` need no entry of their own: they're ALREADY above, reused
    // for both shapes (a scalar/array in the old flat form, a mapping in
    // the new grouped one).
    "resources",
    "security",
    "storage",
    "limits",
];

/// Re-deserializes a FLAT `kind: Container` document's spec, accepting BOTH
/// the historic flat shape (every field at the top level — still fully
/// supported) and a newer GROUPED one (`resources:`/`network:`/`security:`/
/// `storage:`/`env:`/`limits:`), by hoisting each group's sub-fields to
/// their flat top-level name on the raw YAML `Value` BEFORE the
/// strongly-typed `ContainerSpec` (unchanged) ever sees it — same pattern as
/// `cmd::vm::vm_spec_of`/`normalize_vm_spec`, see its doc for the reasoning.
/// Only the FLAT spec gets this treatment — the Pod-shaped form
/// (`spec.containers[]`) already mirrors k8s's own grouping
/// (`resources.limits`/`securityContext`/...), nothing to improve there.
pub(crate) fn container_spec_of(doc: &ManifestDoc) -> Result<ContainerSpec> {
    // Before the hoist, because the hoist is what hides this: `hoist` opens
    // with `if m.contains_key(to) { return; }`, so a field written BOTH in its
    // group and flat kept the flat value and threw the grouped one away
    // without a word, whichever came first in the file. Measured on
    // `develop` 7ae9c7702: `memory: 256M` beside `resources: { memory: 1G }`
    // validated clean, planned clean, and ran with 256M.
    if let Some(collisions) = group_and_flat_collisions(&doc.spec) {
        return Err(Error::Invalid(format!(
            "Container '{}': {collisions}",
            doc.metadata.name
        )));
    }
    let normalized = normalize_container_spec(doc.spec.clone());
    let spec: ContainerSpec = serde_yaml::from_value(normalized).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf(
                "{kind} '{name}': invalid spec",
                &[("kind", &doc.kind), ("name", &doc.metadata.name)],
            )
        ))
    })?;
    // Refused here, where both the plan and the apply read the spec, so a
    // block that names no login never reaches a record.
    if let Some(c) = &spec.credentials {
        c.validate()
            .map_err(|e| Error::Invalid(format!("Container '{}': {e}", doc.metadata.name)))?;
    }
    // Same place, same reason: `parse_restart_policy` was reached by the
    // `--restart` FLAG (a clap `value_parser`) and by the Docker API shim, and
    // by nothing on the manifest path — so `restartPolicy: alway` was stored
    // verbatim, and then recognised by NOBODY. `policy_supervised` splits on
    // `:` and matches three names, so the container was never supervised;
    // `boot::wants_to_be_up` matches two, so `system boot enable` left it out
    // of boot persistence; and `check_auto_remove` did not see the `--rm`
    // conflict either. The author asked for a restart and got none, with no
    // warning anywhere — the silence, not the spelling, is the defect.
    parse_restart_policy(&spec.restart)
        .map_err(|e| Error::Invalid(format!("Container '{}': {e}", doc.metadata.name)))?;
    Ok(spec)
}

/// A field written in its GROUP and flat at the same time, named rather than
/// silently resolved.
///
/// `hoist` begins with `if m.contains_key(to) { return; }`. That line is the
/// whole defect: the flat spelling wins and the grouped one is discarded with
/// no warning, in either file order. On a memory ceiling that is not a
/// cosmetic difference — the author who moved to the grouped shape and left a
/// stale flat field runs with the stale one and is told nothing.
///
/// It is the same failure mode the comment inside `normalize_container_spec`
/// already names for the `env:` bug: «Accepted-then-ignored is the failure
/// mode this repo has removed everywhere else; it survived here because
/// nothing ever compared the parsed spec against the file.»
///
/// **Refused even when the two values are equal**, on purpose and for
/// consistency: serde already refuses a field written under both its canonical
/// name and its alias with `duplicate field`, equal values included (measured
/// on `restartPolicy`/`restart_policy`, `sshKeys`/`ssh_keys`,
/// `extraNics`/`extra_nics`, `cpuModel`/`cpu_model`, `vcpusMax`/`vcpus_max`).
/// Two doors to one field answering differently would be the ambiguity this
/// removes, by another name. Equal today also means one of them is edited
/// tomorrow and the other is not.
///
/// Returns `None` when there is nothing to say, so the caller reads as a
/// refusal and not as a check that always runs.
pub(crate) fn group_and_flat_collisions(spec: &serde_yaml::Value) -> Option<String> {
    let m = spec.as_mapping()?;
    let mut hits: Vec<String> = Vec::new();
    for (group, pairs) in CONTAINER_GROUPS {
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

/// The grouped form's tables: group name -> (sub-key, flat field it becomes).
/// ONE source for both the hoist and the unknown-sub-key check — two copies
/// would drift, silently, in exactly the way that check exists to stop.
const CONTAINER_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "resources",
        &[
            ("memory", "memory"),
            ("cpus", "cpus"),
            ("cpuWeight", "cpuWeight"),
            ("cpuset", "cpuset"),
            ("cgroupParent", "cgroupParent"),
            ("ioWeight", "ioWeight"),
        ],
    ),
    (
        "security",
        &[
            ("privileged", "privileged"),
            ("readOnly", "readOnly"),
            ("capAdd", "capAdd"),
            ("capDrop", "capDrop"),
            ("securityOpt", "securityOpt"),
            ("apparmor", "apparmor"),
            ("selinux", "selinux"),
            ("userns", "userns"),
            ("hostPid", "hostPid"),
            ("hostIpc", "hostIpc"),
            ("detect", "detect"),
        ],
    ),
    ("storage", &[("volumes", "volumes"), ("tmpfs", "tmpfs")]),
    (
        "limits",
        &[
            ("ulimit", "ulimit"),
            ("sysctl", "sysctl"),
            ("gpus", "gpus"),
            ("devices", "devices"),
        ],
    ),
];

/// Sub-keys accepted inside the grouped `network:` mapping.
const CONTAINER_NETWORK_KEYS: &[&str] = &[
    "name",
    "ports",
    "expose",
    "alias",
    "knows",
    "rateBps",
    "rateBurst",
];

/// Sub-keys of the GROUPED `env:` form. A plain `KEY: value` mapping is the
/// other accepted shape and every key in it is the user's own variable, so it
/// is never checked against this list.
const CONTAINER_ENV_KEYS: &[&str] = &["vars", "files", "secrets", "secretFiles"];

/// Sub-keys inside a grouped spec that the hoist does not know — and therefore
/// throws away.
///
/// Pure, and reading the spec BEFORE `normalize_container_spec` touches it.
/// Returns dotted paths (`resources.memory`) so the message names the exact
/// line to fix.
///
/// Two shapes are deliberately NOT checked, because in them every key is the
/// user's own data rather than a field name: a `network:` that is a plain string
/// (the flat form) and an `env:` that is a plain `KEY: value` mapping. `env` is
/// only checked when it is the grouped form, which is what having one of
/// `vars`/`files`/`secrets`/`secretFiles` means — the same test the normalizer
/// itself makes.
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
    scan("network", &|k| CONTAINER_NETWORK_KEYS.contains(&k));
    if let Some(Value::Mapping(env)) = m.get("env") {
        if CONTAINER_ENV_KEYS
            .iter()
            .any(|k| env.get(Value::from(*k)).is_some())
        {
            scan("env", &|k| CONTAINER_ENV_KEYS.contains(&k));
        }
    }
    for (group, pairs) in CONTAINER_GROUPS {
        scan(group, &|k| pairs.iter().any(|(from, _)| *from == k));
    }
    out
}

/// Hoists each recognized group's sub-fields to their flat top-level name.
/// Pure, testable independently of serde — see `cmd::vm::normalize_vm_spec`
/// for the general pattern this mirrors, including the precedence rule (an
/// explicit flat key always wins over a grouped one of the same target).
///
/// `network` and `env` are the two special cases: their OLD flat forms are a
/// SCALAR (`network: host`) and a SEQUENCE (`env: ["K=v"]`) respectively —
/// the NEW grouped forms are MAPPINGS, so the two are told apart by the YAML
/// node's own type, same trick as `network` in `normalize_vm_spec`.
fn normalize_container_spec(mut v: serde_yaml::Value) -> serde_yaml::Value {
    use serde_yaml::Value;
    let Value::Mapping(m) = &mut v else {
        return v;
    };

    if let Some(Value::Mapping(net)) = m.get("network").cloned() {
        m.remove("network");
        if let Some(name) = net.get("name") {
            m.insert(Value::from("network"), name.clone());
        }
        hoist(m, &net, "ports", "ports");
        hoist(m, &net, "expose", "expose");
        hoist(m, &net, "alias", "networkAlias");
        hoist(m, &net, "knows", "knows");
        hoist(m, &net, "rateBps", "netBps");
        hoist(m, &net, "rateBurst", "netBurst");
    }
    if let Some(Value::Mapping(env)) = m.get("env").cloned() {
        // Two different mappings can appear under `env`, and telling them apart
        // matters: the GROUPED form (`vars`/`files`/`secrets`/`secretFiles`) and
        // a plain `KEY: value` map, which is what anyone coming from compose or
        // k8s writes.
        //
        // BUG THIS FIXES: only the grouped form was handled, and the `env` key
        // was removed BEFORE checking — so `env: { POSTGRES_PASSWORD: dev }` was
        // accepted and silently dropped. It shipped that way in
        // `examples/networking/dependency.yaml`, where it meant the example's Postgres came
        // up with no password variable at all. Accepted-then-ignored is the
        // failure mode this repo has removed everywhere else; it survived here
        // because nothing ever compared the parsed spec against the file.
        let grouped = ["vars", "files", "secrets", "secretFiles"]
            .iter()
            .any(|k| env.get(*k).is_some());
        m.remove("env");
        if grouped {
            if let Some(vars) = env.get("vars") {
                m.insert(Value::from("env"), vars.clone());
            }
            hoist(m, &env, "files", "envFile");
            hoist(m, &env, "secrets", "secret");
            hoist(m, &env, "secretFiles", "secretFiles");
        } else {
            // `{K: v}` → `["K=v"]`, the flat form the engine already speaks.
            let vars: Vec<Value> = env
                .iter()
                .map(|(k, v)| {
                    let key = k.as_str().unwrap_or_default();
                    let val = match v {
                        Value::String(s) => s.clone(),
                        Value::Null => String::new(),
                        other => serde_yaml::to_string(other)
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    };
                    Value::from(format!("{key}={val}"))
                })
                .collect();
            m.insert(Value::from("env"), Value::Sequence(vars));
        }
    }
    for (group, pairs) in CONTAINER_GROUPS {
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

use delonix_compute::pod::{default_net_private, default_restart, default_true};
/// `host`/`none` are the two built-in networks (no user bridge); anything else
/// is the name of a custom `delonix network` to attach to.
/// How to show the network mode, crossing the INTENT with the RESULT.
///
/// Pure and tested on purpose: it is the only thing that separates a degradation
/// from a deliberate choice, and a regression here makes it invisible again.
pub(crate) fn net_mode_display(c: &delonix_compute::Container) -> String {
    match (c.net_mode.as_deref(), c.network.as_deref()) {
        // Shares another container's netns (`--net container:<name>`): shows the
        // INTENT, never a network — there is no own `network` to report here.
        (Some(asked), _) if asked.starts_with("container:") => asked.to_string(),
        // Attached to the network it asked for — the normal case.
        (_, Some(net)) => net.to_string(),
        // Explicitly asked for host/none, or the default private uplink: nothing wrong.
        (Some("host"), None) => "host".to_string(),
        (Some("none"), None) => "none".to_string(),
        (Some("private"), None) => "private".to_string(),
        // Asked for a NETWORK and does not have it. This is the case that was mute.
        (Some(asked), None) => format!("host (degraded: asked for '{asked}')"),
        // Record predating this field: we do not invent intent.
        (None, None) => "host".to_string(),
    }
}

pub(crate) use delonix_compute::pod::parse_add_host;

use delonix_compute::preflight::custom_net_name;

/// Whitelist for a container's name: alnum + `-`/`_`, non-empty, doesn't
/// start with `-`. Deliberately excludes `.` (unlike `delonix_vm::
/// valid_vm_name`, which allows it) — see the call site for why: a dotted
/// container name is indistinguishable from an external FQDN to the DNS
/// resolver's whole-name match, letting it hijack that domain node-wide.
fn valid_container_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Why `run` refuses `cname` as a container name, `None` when it does not. The
/// ONE text: `cmd_run` (and so `apply`) answers with it, and [`name_problem`]
/// hands it to the manifest graph check, so `stack validate` and `plan` refuse
/// the same name with the same words before anything is written.
fn name_refusal(cname: &str) -> Option<String> {
    (!valid_container_name(cname)).then(|| {
        format!(
            "invalid container name '{cname}' — only letters, digits, '-', '_' allowed (no '.': \
             a dotted name would be indistinguishable from an external domain to internal DNS \
             resolution, letting a container hijack that domain node-wide)"
        )
    })
}

/// A `kind: Container` document whose name the apply's `run` would refuse.
/// Both shapes of the spec run under `metadata.name` (see [`doc_run_opts`]).
/// `plan` showed such a document as «to create» and `apply` then refused it
/// (finding `semantics-plan-vs-apply`, 2026-12-08); the graph check now asks
/// this, like a VM's `shape_problem`.
pub(crate) fn name_problem(doc: &ManifestDoc) -> Option<String> {
    name_refusal(&doc.metadata.name)
}

// The Pod-shaped `kind: Container` types and their translators live in the
// Compute context (`delonix_compute::pod`). These wrappers keep the names the
// rest of the CLI calls, and print the translators' warnings in the operator's
// language — the context returns them as data and never prints.
#[cfg(test)]
use delonix_compute::pod::HostAlias;
pub(crate) use delonix_compute::pod::{PodSpec, POD_CONTAINER_FIELDS, POD_SPEC_FIELDS};

/// Prints each translation notice ONCE per invocation.
///
/// One document is translated more than once in a single command: `stack apply`
/// builds the plan (`desired`), then applies, and each pass hands back the same
/// notices. Measured: the emptyDir warning came out three times for one volume.
fn print_notices(notices: &[delonix_compute::Notice]) {
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    for n in notices {
        let args: Vec<(&str, &str)> = n.args.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let line = super::po::tf(n.template, &args);
        if first_time(&SEEN, &line) {
            eprintln!("{line}");
        }
    }
}

/// `true` the first time `line` is offered to `seen`.
fn first_time(seen: &std::sync::Mutex<Vec<String>>, line: &str) -> bool {
    let mut seen = seen.lock().unwrap_or_else(|p| p.into_inner());
    if seen.iter().any(|s| s == line) {
        return false;
    }
    seen.push(line.to_string());
    true
}

/// `metadata.labels` of the document, as the `k=v` list `RunOpts.labels` takes,
/// with the spec's own `labels:` after them so the spec wins on a repeated key.
///
/// Until this existed `metadata.labels` never reached a container: the doc was
/// parsed, carried and printed by `describe`, and nothing put it on the record.
/// A `Service` selects by the labels on `Container.labels`, so the published
/// `examples/networking/service.yaml` — which writes them under `metadata` — matched no
/// workload. Found by applying a Stack for real, not by a test: the unit tests
/// only ever asserted that the label survived into the document.
fn with_metadata_labels(
    spec_labels: Vec<String>,
    meta: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    meta.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .chain(spec_labels)
        .collect()
}

fn pod_to_run_opts(name: &str, namespace: Option<String>, pod: PodSpec) -> Result<RunOpts> {
    let mut notices = Vec::new();
    let out = delonix_compute::pod::pod_to_run_opts(name, namespace, pod, &mut notices);
    print_notices(&notices);
    out
}

/// `delonix_compute::pod::pod_init_run_opts`, with its notices printed.
pub(crate) fn pod_init_run_opts(
    name: &str,
    namespace: Option<String>,
    inits: Vec<delonix_compute::pod::PodContainer>,
    spec: &PodSpec,
    netns: &str,
) -> Result<Vec<RunOpts>> {
    let mut notices = Vec::new();
    let out =
        delonix_compute::pod::pod_init_run_opts(name, namespace, inits, spec, netns, &mut notices);
    print_notices(&notices);
    out
}

pub(crate) fn pod_member_run_opts(
    name: &str,
    namespace: Option<String>,
    spec: PodSpec,
    netns: &str,
) -> Result<Vec<RunOpts>> {
    let mut notices = Vec::new();
    let out = delonix_compute::pod::pod_member_run_opts(name, namespace, spec, netns, &mut notices);
    print_notices(&notices);
    out
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// Run in the background and print the ID.
    #[arg(short, long)]
    detach: bool,
    /// Keep STDIN open (Docker/Podman `-i`): a foreground `run` reads the operator's stdin only with this flag (otherwise `/dev/null`), and `-it` gives an interactive shell. See `docs/cli-stability.md`.
    #[arg(short = 'i', long)]
    interactive: bool,
    /// Allocate a TTY (Docker/Podman `-t`); a foreground `run` inherits the operator's terminal (no pty is synthesized when stdout is not one). See `docs/cli-stability.md`.
    #[arg(short = 't', long)]
    tty: bool,
    /// Container name (default: `dlx-<id>`).
    #[arg(long)]
    name: Option<String>,
    /// Hostname inside the container (UTS namespace + `/etc/hostname`). Default:
    /// the container name (docker `--hostname`).
    #[arg(long)]
    hostname: Option<String>,
    /// Run the process as this user: `uid[:gid]` or `name[:group]` (docker
    /// `--user`). Names are resolved in the image's `/etc/passwd`/`/etc/group`.
    #[arg(short = 'u', long)]
    user: Option<String>,
    /// Network: `private` (default, rootless) — the container's own netns with a
    /// slirp4netns outbound uplink, like Podman rootless; `host` (shares the
    /// host's netns); `none` (isolated netns with no connectivity);
    /// `container:<name>` (shares an already-running container's netns — same IP
    /// and ports, Docker/Podman parity); or the NAME of a network created with
    /// `delonix network create`.
    // `--network` is Docker/Podman's spelling for the same selection; a
    // `visible_alias` makes `docker run --network mynet` work verbatim without a
    // second arg or a new help string to translate. The default is `private` so a
    // bare `delonix run` isolates the container's network (rootless) instead of
    // sharing the host's; rootful treats `private` as host-shared for now.
    #[arg(long, visible_alias = "network", default_value = "private", add = ArgValueCandidates::new(super::complete::networks))]
    net: String,
    /// Logical ISOLATION namespace (default `default`). Containers in different
    /// namespaces cannot reach each other (even on the same network); only a
    /// `kind: Dependency` crosses the boundary.
    #[arg(long, add = ArgValueCandidates::new(super::complete::namespaces))]
    namespace: Option<String>,
    /// Auto-register this container's HTTP port in the L7 proxy under its internal
    /// FQDN `<name>.<namespace>.delonix.internal` (reachable via the proxy). Needs
    /// `--net <network>`. Removed automatically on `container rm`.
    #[arg(long)]
    expose: Option<u16>,
    /// Volume/bind mount, `name:/target[:ro]` or `/host:/target[:ro]`. Repeatable.
    #[arg(short = 'v', long = "volume")]
    volumes: Vec<String>,
    /// Mount all the volumes of another container (Docker/Podman `--volumes-from`), `<container>[:ro|:rw]`. Repeatable.
    #[arg(long = "volumes-from", add = ArgValueCandidates::new(super::complete::containers))]
    volumes_from: Vec<String>,
    /// Mount in Docker/Podman `--mount` syntax: `type=bind|volume|tmpfs,source=…,target=…[,readonly]`. An alternative to `-v`. Repeatable.
    #[arg(long = "mount")]
    mounts_flag: Vec<String>,
    /// Publish a port, `[hostIp:]hostPort:contPort[/tcp|udp]` or just `port`. Repeatable.
    /// SAFE BY DEFAULT: without `hostIp` the port binds to `127.0.0.1` only — reachable
    /// from the host itself, NOT from a browser on another machine. Name the address to
    /// widen it: `0.0.0.0:8080:80` (every interface), `192.168.1.10:8080:80` (one), or the
    /// libvirt gateway to reach it from VMs (see `delonix vm reach`).
    /// With the default `--net private` (and with `--net host` once a port is published) the container has its own
    /// netns with userspace NAT (slirp4netns, like rootless podman); with `--net
    /// <network>` it publishes via the ingress (nft DNAT + hostfwd on the single slirp).
    #[arg(short = 'p', long = "publish")]
    publish: Vec<String>,
    /// Publish every port the image EXPOSEs, each on an ephemeral host port (Docker/Podman `--publish-all`/`-P`).
    #[arg(short = 'P', long = "publish-all")]
    publish_all: bool,
    /// Privileged container (all caps, seccomp off) — trusted workloads.
    #[arg(long)]
    privileged: bool,
    /// Override the image's ENTRYPOINT (COMMAND becomes the arguments to this
    /// binary; `--entrypoint ""` clears it and runs just the COMMAND).
    #[arg(long)]
    entrypoint: Option<String>,
    /// Working directory the container's process starts in (default: the
    /// image's own configured workdir, or `/`). Persists in the record — an
    /// `exec -w` overrides it for that one call only.
    #[arg(short = 'w', long = "workdir")]
    workdir: Option<String>,
    /// Remove the container when the process exits (with `-d`, its supervisor
    /// does). Refused with a `--restart` policy other than `no`, as in Docker.
    #[arg(long)]
    rm: bool,
    /// When to pull the image (Docker/Podman `--pull`): `missing` (default — pull only if absent), `always` (pull before starting), `never` (fail if absent, never fetch).
    #[arg(long, value_parser = ["missing", "always", "never"], default_value = "missing")]
    pull: String,
    /// Platform of the image to pull (Docker/Podman `--platform`, e.g. `linux/amd64`, `linux/arm64`). Fetches that variant; a cross-arch image may not run on this host.
    #[arg(long)]
    platform: Option<String>,
    /// Restart policy (only with `-d`): `no` (default), `on-failure[:max]`,
    /// `always`, `unless-stopped`. A detached supervisor (one per container,
    /// ephemeral — there's no daemon) becomes the container's parent, captures
    /// the real exit code, and restarts it according to the policy.
    #[arg(long, default_value = "no", value_parser = parse_restart_policy)]
    restart: String,
    /// Attach a host device, `/dev/x[:/dev/y]`. Repeatable. The container's
    /// `/dev` is a tmpfs with a curated list (null/zero/tty/...); this
    /// adds real host nodes to it, like `docker --device`.
    #[arg(long = "device")]
    devices: Vec<String>,
    /// Additional environment variables (`KEY=VAL`), repeatable.
    #[arg(short = 'e', long = "env")]
    env: Vec<String>,
    /// Label (`KEY=VAL`), repeatable — e.g. `io.x-k8s.kind.role=control-plane`
    /// enables the dedicated cgroup2 delegation for Kind nodes (see `setup_node_cgroup_ns`).
    #[arg(long = "label")]
    labels: Vec<String>,
    /// Read labels from a file (`KEY=VAL` per line), like `--env-file`. Repeatable. An explicit `--label` on the same key wins.
    #[arg(long = "label-file")]
    label_file: Vec<String>,
    /// OCI annotation (`key=value`), repeatable — non-identifying metadata stored on the container (shown in `delonix inspect`).
    #[arg(long = "annotation")]
    annotations: Vec<String>,
    // ---- resources (cgroup v2) ----
    /// Memory limit (`64M`, `2G`, `max`). Default: a quarter of the engine's
    /// budget (`DELONIX_DEFAULT_PCT`); `max` lifts the cap entirely.
    #[arg(short = 'm', long)]
    memory: Option<String>,
    /// Soft memory reservation (`memory.low`, Docker/Podman `--memory-reservation`, e.g. `256m`): memory the kernel tries NOT to reclaim under pressure. A floor, not a cap.
    #[arg(long = "memory-reservation")]
    memory_reservation: Option<String>,
    /// Memory + swap TOTAL (Docker/Podman `--memory-swap`, e.g. `1g`; `-1` = unlimited swap). The swap allowance is this minus `--memory`.
    #[arg(long = "memory-swap", allow_hyphen_values = true)]
    memory_swap: Option<String>,
    /// Max number of processes (`pids.max`, Docker/Podman `--pids-limit`); `-1` = unlimited. Default: the engine's anti-fork-bomb ceiling.
    #[arg(long = "pids-limit", allow_hyphen_values = true)]
    pids_limit: Option<String>,
    /// Signal `stop` sends first (Docker/Podman `--stop-signal`, e.g. `SIGINT` or `2`). Default `SIGTERM`; `SIGKILL` still follows after the grace period.
    #[arg(long = "stop-signal")]
    stop_signal: Option<String>,
    /// Seconds `stop` waits before `SIGKILL` (Docker/Podman `--stop-timeout`). An explicit `stop -t` overrides it.
    #[arg(long = "stop-timeout")]
    stop_timeout: Option<u64>,
    /// CPU quota (number of cores, e.g. `0.5`, `2`), or `elastic`: use every
    /// core the engine may use while they are free, and fall back to a share by
    /// weight under contention. Default: the lesser of 1.0 and a quarter of the
    /// engine's budget.
    #[arg(short = 'c', long)]
    cpus: Option<String>,
    /// Relative CPU weight (`cpu.weight`, 1–10000) under contention.
    #[arg(long = "cpu-weight", value_parser = parse_cgroup_weight)]
    cpu_weight: Option<String>,
    /// Docker/Podman `--cpu-shares` (2–262144), converted onto `cpu.weight`; `--cpu-weight` wins if both are given.
    #[arg(long = "cpu-shares", value_parser = parse_cpu_shares)]
    cpu_shares: Option<String>,
    /// CPUs the container is pinned to (`cpuset.cpus`, e.g. `0-3`, `0,2`).
    // Docker/Podman spell this `--cpuset-cpus`; a `visible_alias` accepts that
    // verbatim (same `cpuset.cpus`, no new help string).
    #[arg(long, visible_alias = "cpuset-cpus")]
    cpuset: Option<String>,
    /// Internal: the kubelet's cgroup for this pod (CRI `cgroup_parent`, ADR 0038).
    /// Unspecified limits mean no limit under it.
    #[arg(long = "kube-cgroup-parent", hide = true)]
    kube_cgroup_parent: Option<String>,
    /// Tune the out-of-memory killer score (Docker/Podman `--oom-score-adj`, -1000 to 1000); higher means killed sooner. Also the CRI `LinuxContainerResources.oom_score_adj` (ADR 0038 item 3), written to `/proc/<pid>/oom_score_adj` at spawn.
    #[arg(long = "oom-score-adj", allow_hyphen_values = true, value_parser = parse_oom_score_adj)]
    oom_score_adj: Option<i32>,
    /// Internal: CRI `LinuxContainerResources.cpuset_mems` (ADR 0038 item 3),
    /// mirrors `--kube-cgroup-parent`/`--oom-score-adj` so this field is
    /// reachable without a kubelet. NOT spelled `--cpuset-mems` — that is a
    /// Docker-ism this engine deliberately does not have on the stable CLI
    /// (see `the_docker_spellings_are_not_ours`), and this flag only exists
    /// for debugging the CRI path.
    #[arg(long = "kube-cpuset-mems", hide = true)]
    cpuset_mems: Option<String>,
    /// Internal: CRI `LinuxContainerResources.hugepage_limits` (ADR 0038 item 3),
    /// repeatable `<page_size>=<limit_bytes>` (e.g. `2MB=1048576`).
    #[arg(long = "hugepage-limit", hide = true, value_parser = parse_hugepage_limit)]
    hugepage_limits: Vec<(String, u64)>,
    /// Internal: CRI `LinuxContainerResources.unified` (ADR 0038 item 3),
    /// repeatable `<cgroup file>=<value>` (e.g. `memory.high=100000000`).
    #[arg(long = "unified", hide = true, value_parser = parse_unified_entry)]
    unified: Vec<(String, String)>,
    /// Relative I/O weight (`io.weight`, 1–10000).
    #[arg(long = "io-weight", value_parser = parse_cgroup_weight)]
    io_weight: Option<String>,
    /// Docker/Podman `--blkio-weight` (10–1000), mapped onto `io.weight`; `--io-weight` wins if both are given.
    #[arg(long = "blkio-weight", value_parser = parse_blkio_weight)]
    blkio_weight: Option<String>,
    /// Absolute read limit from the store's disk (`10mb`, `1g`). Docker's `--device-read-bps`.
    #[arg(long = "device-read-bps")]
    device_read_bps: Option<String>,
    /// Absolute write limit to the store's disk (`10mb`, `1g`). Docker's `--device-write-bps`.
    #[arg(long = "device-write-bps")]
    device_write_bps: Option<String>,
    /// Absolute read IOPS limit from the store's disk.
    #[arg(long = "device-read-iops")]
    device_read_iops: Option<String>,
    /// Absolute write IOPS limit to the store's disk.
    #[arg(long = "device-write-iops")]
    device_write_iops: Option<String>,
    // ---- security ----
    /// Read-only rootfs (writes go to tmpfs/volumes).
    #[arg(long = "read-only")]
    read_only: bool,
    /// Run a tiny init as PID 1 that reaps orphaned processes and forwards signals (Docker/Podman `--init`); the image command runs as its child.
    #[arg(long)]
    init: bool,
    /// File-mode creation mask for the container process, in octal (Podman `--umask`, e.g. `0077`). Default keeps the runtime `0022`.
    #[arg(long, value_name = "MASK")]
    umask: Option<String>,
    /// Cgroup namespace mode: `private` (own cgroup namespace) or `host` (share the host's view) (Docker/Podman `--cgroupns`). Default `private`.
    #[arg(long = "cgroupns", value_name = "MODE")]
    cgroupns: Option<String>,
    /// Add a capability (e.g. `NET_ADMIN`). Repeatable.
    #[arg(long = "cap-add")]
    cap_add: Vec<String>,
    /// Drop a capability. Repeatable.
    #[arg(long = "cap-drop")]
    cap_drop: Vec<String>,
    /// Let this container send from a source prefix besides its own address, for
    /// a container that routes (`a.b.c.d/len`, repeatable). Only inside a prefix
    /// the node policy grants (`allowedSourcePrefixes`); every use is logged.
    #[arg(long = "allow-source", value_name = "PREFIX")]
    allow_source: Vec<String>,
    /// Switch anti-spoofing off for this container. Exceptional: only when the
    /// node policy grants it (`allowSourceCheckOptOut`); every use is logged.
    #[arg(long = "no-source-check")]
    no_source_check: bool,
    /// Security options (docker-style), repeatable:
    /// `seccomp=unconfined` | `seccomp=<profile.json>` (OCI/runc format) |
    /// `apparmor=<profile>` | `no-new-privileges[=true|false]` (default true,
    /// stricter than docker/podman).
    #[arg(long = "security-opt")]
    security_opt: Vec<String>,
    /// AppArmor profile to apply (`unconfined`, `delonix-default`, or an
    /// already-loaded name). `delonix-default` is loaded automatically.
    #[arg(long)]
    apparmor: Option<String>,
    /// SELinux context/profile to apply.
    #[arg(long)]
    selinux: Option<String>,
    /// User namespace: enables the subuid mapping (default in rootless).
    #[arg(long)]
    userns: bool,
    /// Disable the automatic activation of the user namespace.
    #[arg(long = "no-userns")]
    no_userns: bool,
    /// Share the host's PID namespace (`--pid host`).
    #[arg(long = "host-pid")]
    host_pid: bool,
    /// Share the host's IPC namespace.
    #[arg(long = "host-ipc")]
    host_ipc: bool,
    /// PID namespace (Docker/Podman `--pid`): `host` shares the host's, `private` (default) its own. `--pid host` == `--host-pid`.
    #[arg(long = "pid")]
    pid_mode: Option<String>,
    /// IPC namespace (Docker/Podman `--ipc`): `host` shares the host's, `private` (default) its own. `--ipc host` == `--host-ipc`.
    #[arg(long = "ipc")]
    ipc_mode: Option<String>,
    /// UTS namespace (Docker/Podman `--uts`): `host` shares the host's hostname, `private` (default) its own. `--hostname` cannot be combined with `--uts host`.
    #[arg(long = "uts")]
    uts_mode: Option<String>,
    /// Detection mode: seccomp in log mode (doesn't block), to discover syscalls.
    #[arg(long)]
    detect: bool,
    // ---- secrets & env ----
    /// Inject a secret from the vault (`name`), as an environment variable.
    /// Repeatable. With `--secret-files`, it goes to `/run/secrets/<name>`.
    #[arg(long, add = ArgValueCandidates::new(super::complete::secrets))]
    secret: Vec<String>,
    /// The `--secret`s come in as files in `/run/secrets/` (tmpfs), not env.
    #[arg(long = "secret-files")]
    secret_files: bool,
    /// Inject a config from the store (`name`), as an environment variable. The
    /// cleartext sibling of `--secret`. Repeatable. With `--config-files`, it goes
    /// to `/run/config/<key>`.
    #[arg(long, add = ArgValueCandidates::new(super::complete::configs))]
    config: Vec<String>,
    /// The `--config`s come in as files in `/run/config/` (tmpfs), not env.
    #[arg(long = "config-files")]
    config_files: bool,
    /// Load variables from a `.env` file (`KEY=VAL` per line). Repeatable.
    #[arg(long = "env-file")]
    env_file: Vec<String>,
    /// (internal) `KEY=VAL` entries separated by NUL — the `/proc/<pid>/environ`
    /// format. Used by `delonix-cri`: values arrive byte-exact (newlines,
    /// spaces) and never on the argv. Applied before `-e`, which still wins.
    #[arg(long = "env-file0", hide = true)]
    env_file0: Vec<String>,
    // ---- fs & limits ----
    /// Mount a tmpfs (`/path[:options]`). Repeatable.
    #[arg(long)]
    tmpfs: Vec<String>,
    /// Size of `/dev/shm` (Docker/Podman `--shm-size`, e.g. `64m`, `1g`); default 64 MiB.
    #[arg(long = "shm-size")]
    shm_size: Option<String>,
    /// Ulimit (`nofile=1024:2048`). Repeatable.
    #[arg(long)]
    ulimit: Vec<String>,
    /// DNS server for the container's `/etc/resolv.conf`. Repeatable.
    /// Overrides the resolver the engine would pick (network gateway, slirp,
    /// or the host's copy).
    #[arg(long = "dns")]
    dns: Vec<String>,
    /// DNS search domain. Repeatable.
    #[arg(long = "dns-search")]
    dns_search: Vec<String>,
    /// `resolv.conf` option (`ndots:2`, `timeout:1`). Repeatable.
    #[arg(long = "dns-option")]
    dns_option: Vec<String>,
    /// Supplementary group id for the process (`--group-add 1234`).
    /// Repeatable. Applied even when the container runs as root — a root
    /// process still needs a group to reach a mounted share.
    #[arg(long = "group-add")]
    group_add: Vec<String>,
    /// Make a path unreadable inside the container (`--masked-path /proc/kcore`).
    /// Repeatable. A file is covered with `/dev/null`, a directory with an
    /// empty read-only tmpfs.
    #[arg(long = "masked-path")]
    masked_path: Vec<String>,
    /// Remount a path read-only inside the container (`--readonly-path /proc/sys`).
    /// Repeatable.
    #[arg(long = "readonly-path")]
    readonly_path: Vec<String>,
    /// Container sysctl (`net.core.somaxconn=1024`). Repeatable.
    #[arg(long)]
    sysctl: Vec<String>,
    /// Expose GPUs: `all` | `nvidia` | `dri` (expands to the `/dev` nodes).
    #[arg(long)]
    gpus: Option<String>,
    // ---- network (only with `--net <network>`) ----
    /// Fixed IP on the network (`--net <network>`), e.g. `10.89.0.10`.
    #[arg(long)]
    ip: Option<String>,
    /// The container's DNS alias on the network. Repeatable.
    #[arg(long = "network-alias")]
    network_alias: Vec<String>,
    /// Extra `/etc/hosts` entry, `name:ip` (as Docker/Podman). Repeatable.
    /// PERSISTED: survives `stop`/`start` and `restart`, which rewrite
    /// `/etc/hosts` from scratch.
    #[arg(long = "add-host")]
    add_host: Vec<String>,
    /// With `-d`, block until the image's `HEALTHCHECK` passes (or the
    /// timeout elapses). Replaces the `until curl ...; do sleep; done`
    /// that every script ends up writing. No `HEALTHCHECK` in the image
    /// is a clear error, never a silent instant return.
    #[arg(long = "wait")]
    wait_healthy: bool,
    /// How long `--wait` waits before giving up (seconds).
    #[arg(long = "wait-timeout", default_value_t = 60)]
    wait_timeout: u64,
    // ---- continuous health check ----
    /// Probe command, run with `/bin/sh -c` inside the container. Without
    /// it, the image's own `HEALTHCHECK` is monitored; any other
    /// `--health-*` flag turns monitoring on for an image that has one.
    #[arg(long = "health-cmd")]
    health_cmd: Option<String>,
    /// Seconds between probes.
    #[arg(long = "health-interval", default_value_t = 30)]
    health_interval: u64,
    /// A probe that runs longer than this counts as a failure. The probe
    /// kills ITSELF (the wrapper is `sh`), so nothing is left stuck inside
    /// the container.
    #[arg(long = "health-timeout", default_value_t = 30)]
    health_timeout: u64,
    /// Consecutive failures before the container is `unhealthy`.
    #[arg(long = "health-retries", default_value_t = 3)]
    health_retries: u32,
    /// Grace at startup: failures inside this window do not count, and the
    /// container reads `starting` rather than `unhealthy`.
    #[arg(long = "health-start-period", default_value_t = 0)]
    health_start_period: u64,
    /// Disable the image's HEALTHCHECK entirely (Docker/Podman `--no-healthcheck`): no monitor, no probe.
    #[arg(long = "no-healthcheck")]
    no_healthcheck: bool,
    /// Native HTTP probe the engine runs in the container's netns — no shell or
    /// tools in the image needed. `[:]PORT[/path]`, path defaults to `/`;
    /// healthy on a 2xx/3xx. Excludes `--health-cmd`/`--health-tcp`.
    #[arg(long = "health-http", value_name = "[:]PORT[/path]")]
    health_http: Option<String>,
    /// Native TCP probe the engine runs in the container's netns — healthy if a
    /// connection to the container's own `127.0.0.1:PORT` is accepted. Excludes
    /// `--health-cmd`/`--health-http`.
    #[arg(long = "health-tcp", value_name = "PORT")]
    health_tcp: Option<u16>,
    /// Restrict DNS resolution to these containers (isolation). Repeatable.
    #[arg(long, add = ArgValueCandidates::new(super::complete::containers))]
    knows: Vec<String>,
    /// The container resolves NO other container by name.
    #[arg(long = "knows-none")]
    knows_none: bool,
    /// Join an existing pod's shared netns (Podman `run --pod`): the container
    /// gets the pod's IP and ports and reaches its peers on `127.0.0.1`. The pod
    /// (declared with `kind: Pod`) defines the network, so do NOT combine with
    /// `--net <network>`.
    #[arg(long, add = ArgValueCandidates::new(super::complete::pods))]
    pod: Option<String>,
    /// (internal) init PID of the pod's infra container — join its IPC/UTS
    /// namespaces (shared pod IPC + hostname). Set by `delonix pod`.
    #[arg(long = "pod-infra-pid", hide = true)]
    pod_infra_pid: Option<i32>,
    /// (internal) join the pod infra's PID namespace (k8s `shareProcessNamespace`),
    /// so the pod's containers see each other's processes. Set by `delonix pod`.
    #[arg(long = "pod-shared-pid", hide = true)]
    pod_shared_pid: bool,
    /// Egress bandwidth cap (`10mbit`, `512kbit`). Only with `--net <network>`.
    #[arg(long = "net-bps")]
    net_bps: Option<String>,
    /// Burst for the bandwidth cap. Only with `--net-bps`.
    #[arg(long = "net-burst")]
    net_burst: Option<String>,
    // ---- logs ----
    /// Log driver (`json`, `cri`, ...).
    #[arg(long = "log-driver")]
    log_driver: Option<String>,
    /// Log file path (overrides the default).
    #[arg(long = "log-file")]
    log_file: Option<String>,
    /// CRI format in the log file (for the kubelet/`crictl logs`).
    #[arg(long = "log-cri")]
    log_cri: bool,
    /// Write the created container's id to this file (Docker/Podman `--cidfile`); refused if the file already exists.
    #[arg(long = "cidfile", value_hint = clap::ValueHint::FilePath)]
    cidfile: Option<String>,
    /// Image (e.g. `alpine:3.19`), then the command + arguments (default: the
    /// image's ENTRYPOINT/CMD).
    // Captured as ONE trailing list and split in code (first = image, rest =
    // command, via `split_image_command`) so that — exactly like `docker
    // run`/`podman run`, which stop parsing flags at the first positional —
    // every token after the image is the container's command even when it
    // begins with `-` and would otherwise collide with a `run` flag (e.g. the
    // container's own `--config`). Flags for `run`/`create` itself therefore go
    // BEFORE the image, as in Docker. `value_name` stays "IMAGE" (not "IMAGE
    // [COMMAND...]") so the generated SYNOPSIS reads `<IMAGE>...`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        required = true,
        value_name = "IMAGE",
        add = ArgValueCandidates::new(super::complete::images)
    )]
    image_command: Vec<String>,
}

impl RunArgs {
    /// The image reference: the first element of `image_command`. `required =
    /// true` on the field means a successfully-parsed `RunArgs` always has at
    /// least one element, so this does not panic on a parsed value.
    fn image(&self) -> &str {
        &self.image_command[0]
    }

    /// Splits `image_command` into owned `(image, command)`. Same invariant as
    /// [`RunArgs::image`]: the first element is always present post-parse.
    ///
    /// Refuses an image that begins with `-` — see
    /// [`refuse_leading_dash_operand`] for why that check belongs here and not
    /// in the parser.
    fn split_image_command(image_command: Vec<String>) -> Result<(String, Vec<String>)> {
        let mut it = image_command.into_iter();
        let image = it
            .next()
            .expect("RunArgs.image_command is `required = true`; clap guarantees >= 1 element");
        refuse_leading_dash_operand(Operand::Image, &image)?;
        Ok((image, strip_leading_separator(it.collect())))
    }
}

/// Refuses a first trailing operand that begins with `-`.
///
/// `image_command` and `id_command` carry `allow_hyphen_values` so that every
/// token AFTER the operand reaches the container even when it looks like a flag
/// (`run <img> echo --config`) — the Docker/Podman grammar, and the whole reason
/// the attribute is there. The side effect was that it also made the FIRST token
/// eligible as the operand, so a mistyped flag became the image or the container
/// name. Measured on 0.1.2, before this guard:
///
/// ```text
/// $ delonix run --no-such-flag
/// pulling --no-such-flag…
/// INFO delonix_oci::registry: pulling library/--no-such-flag:latest
///      from registry-1.docker.io
/// error[DX-4401] no such image library/--no-such-flag:latest
/// ```
///
/// That is: a typo left the machine for a public registry, cost a network round
/// trip, and the diagnosis named an IMAGE when what was misspelled was a flag.
/// `exec` had the same shape with `no such container: --flag-…`. Docker 29.9.3
/// and Podman 4.9.3 both answer `unknown flag` with rc=125 and touch no network.
///
/// Neither an OCI reference nor a container name may begin with `-`, so the
/// refusal costs no legitimate input.
///
/// **Why the message names two readings.** By this point clap has already
/// consumed any `--` separator, so this code cannot tell `run --x` from
/// `run -- --x`. Docker can, and answers differently for each (`unknown flag`
/// vs `invalid reference format`, both measured). Rather than guess, the message
/// states the likely reading first and the other second.
/// **Why there are TWO messages and not one with a `{what}` placeholder.** The
/// shared form was written first and is wrong for the catalogue: the two
/// operand nouns have different grammatical genders in the target language, so
/// a single `msgstr` cannot agree with both — the article and the adjective
/// would be wrong for one of them. It is the trap AGENTS.md records under the
/// language section: never share a `msgid` whose translation depends on the
/// subject's gender.
fn refuse_leading_dash_operand(what: Operand, token: &str) -> Result<()> {
    match leading_dash_message(what, token) {
        Some(m) => Err(Error::Invalid(m)),
        None => Ok(()),
    }
}

/// The refusal [`refuse_leading_dash_operand`] gives, as text: `None` when
/// `token` is a legitimate operand.
///
/// Also read by `main.rs` straight after the parse, which reports it as the
/// usage error it is — exit 2, like an unknown flag on any command without a
/// trailing operand. Through `Error::Invalid` the same typo answered 1, the
/// class of a failure of the work, while `delonix ps --no-such-flag` answered
/// 2. The `Err` above stays for the callers that build the operands
/// themselves.
pub(crate) fn leading_dash_message(what: Operand, token: &str) -> Option<String> {
    if !token.starts_with('-') {
        return None;
    }
    let template = match what {
        Operand::Image => {
            "'{token}' begins with `-`, so it is not a valid image reference. If you meant a \
             flag, it is not one this command has — and flags go BEFORE the image. If you \
             meant a literal image, a reference cannot begin with `-`."
        }
        Operand::Container => {
            "'{token}' begins with `-`, so it is not a valid container name. If you meant a \
             flag, it is not one this command has — and flags go BEFORE the container. If \
             you meant a literal container, a name cannot begin with `-`."
        }
    };
    Some(super::po::tf(template, &[("token", token)]))
}

/// Which trailing operand [`refuse_leading_dash_operand`] is guarding.
pub(crate) enum Operand {
    Image,
    Container,
}

/// Drops a single leading `--` from a captured command. With `trailing_var_arg`
/// the image/container already "armed" the trailing list, so a subsequent `--`
/// is taken LITERALLY instead of being consumed as the end-of-options marker —
/// yet Docker/Podman (and callers that defensively insert it, e.g. the CRI's
/// `exec <id> -- <cmd>`) mean it as the separator. Strip exactly one so the
/// command is `<cmd>`, not `-- <cmd>`, matching Docker; a second `--` (a genuine
/// command argument) survives.
fn strip_leading_separator(mut command: Vec<String>) -> Vec<String> {
    if command.first().map(String::as_str) == Some("--") {
        command.remove(0);
    }
    command
}

#[derive(clap::Args)]
pub struct PsArgs {
    /// Include stopped/failed ones.
    #[arg(short, long)]
    all: bool,
    /// Print only the IDs (to compose with `stop`/`rm`).
    #[arg(short, long)]
    quiet: bool,
    /// Output format: `table` (default) or `json` (ADR-0005). `json` honors
    /// `--all` (same filter as the table) and ignores `--quiet`.
    #[arg(short = 'o', long = "output", value_enum, default_value_t)]
    output: super::output::OutputFormat,
    /// Show only the containers of this isolation namespace. Omit to list every one.
    #[arg(short = 'n', long, add = ArgValueCandidates::new(super::complete::namespaces))]
    namespace: Option<String>,
    /// Show the SIZE column — each container's own writable-layer usage
    /// (never the shared read-only image layers). Off by default: it
    /// walks a directory tree per container, the same cost `volumes
    /// inspect` already opts into rather than pays on every listing.
    #[arg(short = 's', long)]
    size: bool,
    /// Add USER and PASSWORD: each container's login (ADR-0048) — declared
    /// with `credentials:`, the documented default of a known image, or `-`.
    /// The password shows where it lives (`(secret NAME)`), not its value.
    #[arg(long)]
    credentials: bool,
    /// With `--credentials`: print the password itself.
    #[arg(long, requires = "credentials")]
    reveal: bool,
}

#[derive(clap::Args)]
pub struct StartArgs {
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
    ids: Vec<String>,
}

#[derive(clap::Args)]
pub struct StopArgs {
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
    ids: Vec<String>,
    /// Seconds until SIGKILL (default: the container's `--stop-timeout`, else 10).
    #[arg(short, long)]
    time: Option<u64>,
}

#[derive(clap::Args)]
pub struct RestartArgs {
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
    ids: Vec<String>,
    /// Seconds until SIGKILL (default: the container's `--stop-timeout`, else 10).
    #[arg(short, long)]
    time: Option<u64>,
}

#[derive(clap::Args)]
pub struct RmArgs {
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
    ids: Vec<String>,
    /// Force (kill it if running).
    #[arg(short, long)]
    force: bool,
    /// Isolation namespace of the target(s). A BARE name is resolved within this
    /// namespace — the symmetric counterpart of `ps -n/--namespace`, so a
    /// container created with `run --namespace team` is removable by name without
    /// hunting for its id. An id, or an explicit `<namespace>/<name>`, is used
    /// as-is (ids are node-wide). Omit for `default`/node-unique names.
    #[arg(short = 'n', long, add = ArgValueCandidates::new(super::complete::namespaces))]
    namespace: Option<String>,
}

#[derive(clap::Args)]
pub struct ExecArgs {
    /// Run the command in the background and return immediately.
    #[arg(short = 'd', long, conflicts_with_all = ["interactive", "tty"])]
    detach: bool,
    /// Interactive (attaches stdin).
    #[arg(short = 'i', long)]
    interactive: bool,
    /// Allocate a pseudo-terminal.
    #[arg(short = 't', long)]
    tty: bool,
    /// Extra environment variable (`KEY=VAL`) for this call only, on top of
    /// the container's own env. Repeatable.
    #[arg(short = 'e', long = "env")]
    pub(crate) env: Vec<String>,
    /// Load variables from a `.env` file (`KEY=VAL` per line). Repeatable.
    #[arg(long = "env-file")]
    pub(crate) env_file: Vec<String>,
    /// Working directory for this call only (default: the container's own
    /// configured `workdir`, or `/`).
    #[arg(short = 'w', long = "workdir")]
    workdir: Option<String>,
    /// Run as this user for this call only: `uid[:gid]` or `name[:group]`
    /// (resolved against the container's own `/etc/passwd`/`/etc/group`).
    /// Default: the container's own configured user.
    #[arg(short = 'u', long = "user")]
    pub(crate) user: Option<String>,
    /// Run this command with full capabilities (seccomp/AppArmor off) for this
    /// call only — does not change the container or other execs.
    #[arg(long)]
    privileged: bool,
    /// Container, then the command + arguments (omit the command for the
    /// bash/sh fallback shell).
    // Captured as ONE trailing list and split in code (first = container, rest =
    // command, via `split_id_command`) so that — like `docker exec`, which stops
    // parsing flags at the container — every token after the container is the
    // command even when it begins with `-` and would collide with an `exec` flag
    // (`-w`, `-u`, `-e`). Flags for `exec` itself therefore go BEFORE the
    // container, as in Docker.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        required = true,
        value_name = "CONTAINER",
        add = ArgValueCandidates::new(super::complete::containers)
    )]
    pub(crate) id_command: Vec<String>,
}

impl ExecArgs {
    /// Splits `id_command` into owned `(container, command)`. `required = true`
    /// on the field guarantees the container is present post-parse.
    /// Refuses a container that begins with `-` — same reasoning as
    /// [`RunArgs::split_image_command`], see [`refuse_leading_dash_operand`].
    pub(crate) fn split_id_command(id_command: Vec<String>) -> Result<(String, Vec<String>)> {
        let mut it = id_command.into_iter();
        let id = it
            .next()
            .expect("ExecArgs.id_command is `required = true`; clap guarantees >= 1 element");
        refuse_leading_dash_operand(Operand::Container, &id)?;
        Ok((id, strip_leading_separator(it.collect())))
    }
}

#[derive(clap::Args)]
pub struct LogsArgs {
    #[arg(add = ArgValueCandidates::new(super::complete::containers))]
    id: String,
    /// Follow the log continuously (exits when the container stops).
    #[arg(short, long)]
    follow: bool,
    // Until 2026-12-15 this flag ALSO required `--log-cri`, and said so in its
    // own help text: "per-line timestamps needed to find the last N". That
    // premise is false — counting the last N lines needs newlines, nothing
    // more — and it cost the engine a real parity gap: `scripts/e2e_grupos.sh`
    // carried `parity-logs-tail` as an xfail because `logs --tail 1` on an
    // ordinary container errored instead of printing the last line.
    /// Show only the last N lines. Works on either log format.
    #[arg(long, value_name = "N")]
    tail: Option<usize>,
    /// Show only lines at or after this point: a duration back from now
    /// (`30s`, `5m`, `2h`, `3d`, `1h30m`), a UTC instant (`2026-12-15`,
    /// `2026-12-15T10:00:00Z`) or Unix seconds (`1700000000`). Requires the
    /// container to have been run with `--log-cri` — a plain log carries no
    /// per-line timestamp to compare against.
    #[arg(long, value_name = "WHEN")]
    since: Option<String>,
    /// Prefix each line with its RFC3339 timestamp. Only available for
    /// containers run with `--log-cri` (`container run --log-cri`) — the
    /// plain log format is raw bytes with no per-line timestamp to show;
    /// a container without it gets a clear error naming the flag, not a
    /// silently-blank column.
    #[arg(short = 't', long)]
    timestamps: bool,
}

// The flags of the verbs this engine ALSO exposes at the root as Docker/Podman
// aliases (`delonix kill`/`attach`/`stats` + the polymorphic `delonix wait`).
// Carved into `#[derive(clap::Args)]` structs — not left inline in the enum —
// for the exact reason #930 did it for run/ps/stop/…: the root alias and the
// `container <verb>` form MUST share ONE flag definition, or the day they drift
// the alias silently stops accepting a flag the group still takes.
#[derive(clap::Args)]
pub struct KillArgs {
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
    ids: Vec<String>,
    /// Signal name (`KILL`, `SIGKILL`, case-insensitive, `SIG` prefix
    /// optional) or number (`9`).
    #[arg(short = 's', long, default_value = "KILL")]
    signal: String,
}

#[derive(clap::Args)]
pub struct WaitArgs {
    // `pub(crate)` because the polymorphic root `delonix wait` (main.rs) builds
    // this struct by hand after deciding, by grammar, that the operands are
    // containers — reaching the SAME handler as `container wait`.
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
    pub(crate) ids: Vec<String>,
}

#[derive(clap::Args)]
pub struct StatsArgs {
    #[arg(add = ArgValueCandidates::new(super::complete::containers))]
    ids: Vec<String>,
}

#[derive(clap::Args)]
pub struct AttachArgs {
    #[arg(add = ArgValueCandidates::new(super::complete::containers))]
    id: String,
    /// Refused: stdin forwarding isn't supported (see the command's own doc above).
    #[arg(short, long)]
    interactive: bool,
}

// FIXME(follow-up): variants with a large size disparity (≥880 B). Boxing the
// fat variants is a real optimization but awkward with clap's `#[derive(Subcommand)]`
// — left for a dedicated change; the cost here is a short-lived CLI.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum ContainerCmd {
    /// Initialize a project with a Delonixfile + manifest.
    ///
    /// Files ALREADY FILLED IN (images included), ready to use without editing
    /// anything.
    Init {
        /// Project directory (default: the current one).
        #[arg(value_hint = clap::ValueHint::DirPath, default_value = ".")]
        dir: PathBuf,
        /// Project name (default: the directory name).
        #[arg(long)]
        name: Option<String>,
        /// Image to use. Omit = fill in with the default image.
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
        /// After generating a template, brings its compose.yaml up (`delonix compose up`) and waits until it is healthy.
        #[arg(long)]
        up: bool,
        #[command(flatten)]
        edge: super::scaffold::EdgeArgs,
    },
    /// Run a container from an image (pulls it if missing).
    Run(RunArgs),
    /// Create a container from an image WITHOUT starting it — the engine's `docker create`.
    ///
    /// The record is registered in `Created` state and the rootfs prepared, but no process runs; `container start <id>` launches it later from the same record. Takes every flag `run` does, and pulls the image if missing.
    Create(RunArgs),
    /// List containers.
    #[command(visible_aliases = ["ls", "list"])]
    Ps(PsArgs),
    /// (Re)start stopped/crashed containers. Always detached.
    ///
    /// Reuses the persistent rootfs (writes made inside the container
    /// survive, like in docker) and the same network/ports/volumes as the
    /// original `run`.
    Start(StartArgs),
    /// Stop one or more containers (SIGTERM, then SIGKILL).
    Stop(StopArgs),
    /// Send a signal to one or more containers (default SIGKILL).
    ///
    /// Unlike `stop`, does not wait or force a `Stopped` status: the real
    /// outcome (e.g. `Crashed` for a `KILL`) is picked up on the next
    /// observation.
    Kill(KillArgs),
    /// Block until one or more containers exit, then print their exit code
    /// (one per line, in the order given).
    Wait(WaitArgs),
    /// Stop then start one or more containers.
    ///
    /// Reuses the persistent rootfs and the original run configuration, like
    /// `start`.
    Restart(RestartArgs),
    /// Give a container a new name.
    Rename {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
        new_name: String,
    },
    /// Published ports of a container (`hostPort/proto -> containerPort`).
    Port {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Remove one or more containers.
    Rm(RmArgs),
    /// Remove every stopped container and the rootfs debris they left behind.
    ///
    /// Also sweeps what no `rm` will ever reach: **orphan rootfs directories**
    /// (containers killed by SIGKILL/crash with no registry entry left), empty
    /// cgroups, orphan ingress refs and host ports held by processes that are
    /// already gone. Images and volumes are untouched — see `image prune` and
    /// `volume prune`.
    Prune {
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Suspend a container's processes (cgroup v2 freezer).
    ///
    /// The state stays in memory, unlike `stop`. Resume with `unpause`.
    Pause {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
        ids: Vec<String>,
    },
    /// Resume a container suspended with `pause`.
    Unpause {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
        ids: Vec<String>,
    },
    /// Create an image from a container's CURRENT rootfs state
    /// (whatever was written inside becomes a new layer).
    Commit {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
        /// Tag for the new image (e.g. `app:v2`).
        tag: String,
    },
    /// Run the image's `HEALTHCHECK` inside the container. Exits with 1 if
    /// `unhealthy` — usable in a script/CI.
    Healthcheck {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Start it and wait until it serves, idempotently.
    ///
    /// The verb a systemd socket unit calls on the first packet, so an idle
    /// workload can be STOPPED and its memory given back while the port it
    /// serves on stays up (ADR-0129 F5). It answers 0 only once the health
    /// probe passes, because whatever called it splices a client's connection
    /// the moment it returns.
    ///
    /// `--install-units` also performs the SWAP: the socket takes the port the
    /// workload publishes, the workload moves to a private one, and both are
    /// shown by `container ls` and `container port`. Carrying a public endpoint
    /// is the opt-in — an idle workload is stopped only when something is there
    /// to start it again.
    Activate {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
        /// Seconds to wait for the health probe to pass before giving up LOUDLY.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Write the socket + proxy units that call this verb on the first packet, and enable them.
        #[arg(long = "install-units")]
        install_units: bool,
        /// Remove the units written by `--install-units`.
        #[arg(long = "uninstall-units", conflicts_with = "install_units")]
        uninstall_units: bool,
        /// Public address:port the socket holds while the workload is stopped — by default the one the workload already publishes.
        #[arg(long)]
        listen: Option<String>,
        /// Seconds the proxy stays after the last connection closes, before the socket re-arms alone.
        #[arg(long = "exit-idle", default_value_t = 300)]
        exit_idle: u64,
    },
    /// Processes running inside a container (read from `cgroup.procs`).
    Top {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Files changed relative to the image: `A` = created/changed, `D` = deleted.
    Diff {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Export a container's filesystem as a tar archive (`docker export`).
    ///
    /// The whole rootfs as an UNCOMPRESSED tar; `/proc`, `/sys` and `/dev`
    /// travel as empty mount points. Unlike `image save`, this carries no image
    /// metadata — just the files, as the container sees their owners.
    Export {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
        /// Write to this file instead of stdout (`docker export -o`).
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Copy files between the host and a container.
    ///
    /// Exactly one side is `container:/path` (e.g. `delonix container cp
    /// web:/etc/nginx.conf .`).
    Cp { src: String, dst: String },
    /// Execute a command inside a running container.
    ///
    /// With no command, tries `bash` and falls back to `sh` (which exists in any image) — `container exec -it <id>` is the interactive shell, same as `container exec -it <id> bash` would give if `bash` is there.
    Exec(ExecArgs),
    /// Test whether a container exists in the store (Podman's `container exists`): prints nothing, exit 0/1.
    Exists {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Show the full spec of one or more containers (Store JSON).
    Inspect {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
        ids: Vec<String>,
    },
    /// Human-readable detail of one or more containers, `kubectl
    /// describe`-style.
    ///
    /// For humans; use `inspect` for script-consumable JSON.
    Describe {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::containers))]
        ids: Vec<String>,
    },
    /// **Reconfigure a RUNNING container without stopping it** — ports,
    /// volumes, and bandwidth cap.
    ///
    /// Unlike docker (where changing a port or a volume forces recreating the
    /// container), here the dataplane doesn't belong to the process lifecycle:
    /// ports are DNAT/hostfwd in front of the network and volumes come in through
    /// the kernel's mount API (`open_tree`/`move_mount`) in the mount namespace of
    /// the already-live container. The PID doesn't change and the process is never
    /// interrupted.
    ///
    /// For which NETWORKS the container is on, see `network connect`/`network
    /// disconnect` — Docker's own verb for that, kept apart from ports/
    /// volumes/limits, which Docker cannot reconfigure hot at all.
    ///
    /// The changes are persisted in the registry, so a later `container start`
    /// reproduces the new configuration, not the original.
    Update {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
        /// Publish one more port hot, `hostPort:contPort[/tcp|udp]`. Repeatable.
        #[arg(short = 'p', long = "publish-add", value_name = "SPEC")]
        publish_add: Vec<String>,
        /// Unpublish a port hot, by HOST PORT. Repeatable.
        #[arg(long = "publish-rm", value_name = "HOST_PORT")]
        publish_rm: Vec<String>,
        /// Mount a volume hot, `name:/target[:ro]` or `/host:/target[:ro]`. Repeatable.
        #[arg(short = 'v', long = "volume-add", value_name = "SPEC")]
        volume_add: Vec<String>,
        /// Unmount hot, by the TARGET path inside the container. Repeatable.
        #[arg(long = "volume-rm", value_name = "TARGET")]
        volume_rm: Vec<String>,
        /// Bandwidth cap, in bit/s with a suffix (`10mbit`, `512kbit`, `1gbit`).
        #[arg(long = "net-rate", value_name = "RATE")]
        net_rate: Option<String>,
        /// Burst for the bandwidth cap (default: ~100 ms of throughput, at least 16 KiB). Only with `--net-rate`.
        #[arg(long = "net-burst", value_name = "BURST")]
        net_burst: Option<String>,
        /// Remove the bandwidth cap.
        #[arg(long = "net-rate-clear", conflicts_with = "net_rate")]
        net_rate_clear: bool,
        /// New memory limit hot (`64M`, `2G`, `max`).
        #[arg(short = 'm', long)]
        memory: Option<String>,
        /// New CPU quota hot (number of cores, e.g. `0.5`, `2`), or `elastic`.
        #[arg(short = 'c', long)]
        cpus: Option<String>,
    },
    /// Resource usage (CPU/memory/PIDs) of the running containers.
    ///
    /// One sample and exits (no stream). With no IDs, shows all running ones.
    Stats(StatsArgs),
    /// Show the logs (detached containers).
    Logs(LogsArgs),
    /// Re-attach to a running container's output stream (output only).
    ///
    /// Same log file `logs -f` reads. Unlike `docker attach`, this is
    /// OUTPUT-ONLY: a detached container's stdin has nowhere to go (this
    /// engine keeps no live conduit to it once started, unlike a persistent
    /// per-container shim) — `-i`/`--stdin` is refused with a clear error
    /// instead of silently doing nothing.
    Attach(AttachArgs),
    /// Apply the `kind: Container` documents of a manifest (idempotent by name).
    ///
    /// An existing container with that name is neither recreated nor checked
    /// for spec drift, see `cmd::manifest`.
    Apply {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
    /// Print the host path to a container's root filesystem (Podman `mount`).
    ///
    /// For a RUNNING container the path is `/proc/<pid>/root`, valid only while it runs; for a stopped flat rootless container it is a real, usable directory on disk.
    Mount {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Counterpart of `mount` (Podman `unmount`, alias `umount`).
    ///
    /// A safe no-op in this engine: `mount` only PRINTS an existing path, it never creates a new mount to tear down, so this leaves the container in exactly the same state.
    #[command(visible_aliases = ["umount"])]
    Unmount {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Create a new STOPPED container from an existing one's configuration (Podman `container clone`).
    ///
    /// Copies the source's spec — image, command, env, mounts, limits — under a new id and name and provisions its own rootfs, WITHOUT starting it. Launch it later with `container start`.
    Clone {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
        /// Name for the clone (default: `<source>-clone`).
        #[arg(long = "name", value_name = "NEW")]
        new_name: Option<String>,
    },
    /// Checkpoint a running container to disk with CRIU (Podman `container checkpoint`).
    Checkpoint {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
    /// Restore a container from a CRIU checkpoint (Podman `container restore`).
    Restore {
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        id: String,
    },
}

/// Converts the shared `RunArgs` — the flags `run` and `create` have in common —
/// into a [`RunOpts`]. `no_start` is the ONE thing that differs between the two
/// verbs: `create` persists the record in `Created` state and stops (the engine's
/// `docker create`), `run` goes on to launch the process; see `cmd_run`. A single
/// conversion here is what keeps the two verbs' behaviour byte-identical save for
/// that one bit.
/// Docker/Podman `--pull` policy, applied before a `run`/`create` touches the
/// image. `missing` (default) is the engine's own resolve-or-pull and a no-op
/// here. `always` force-pulls before starting (a fresh digest every time, like
/// `docker run --pull always`). `never` refuses to fetch: if the image is not
/// already local it fails with a clear reason instead of reaching out.
///
/// Returns the name the container uses: the one given, or, for another
/// architecture, the local name that one is kept under (#1760).
fn apply_pull_policy(
    images: &ImageStore,
    reference: &str,
    policy: &str,
    platform: Option<&str>,
) -> Result<String> {
    // The registry pull takes the ARCH: the middle (or last) component of
    // `os/arch[/variant]`.
    let arch = platform.map(|p| p.split('/').nth(1).unwrap_or(p));
    let local = match arch {
        Some(a) => super::util::local_for_platform(images, reference, a),
        None => images
            .resolve(reference)
            .ok()
            .map(|img| (reference.to_string(), img)),
    };
    if policy != "always" {
        if let Some((name, img)) = local {
            if arch.is_none() {
                warn_other_architecture(reference, &img);
            }
            return Ok(name);
        }
        match (policy, platform) {
            ("never", Some(p)) => {
                return Err(Error::Invalid(format!(
                    "image '{reference}' (platform {p}) is not present locally and `--pull never` \
                     forbids fetching it"
                )))
            }
            ("never", None) => {
                return Err(Error::Invalid(format!(
                "image '{reference}' is not present locally and `--pull never` forbids fetching \
                     it — pull it first (`delonix pull {reference}`) or drop `--pull never`"
            )))
            }
            // "missing": the normal resolve-or-pull downstream handles it.
            (_, None) => return Ok(reference.to_string()),
            _ => {}
        }
    }
    super::util::announce_pull(reference);
    // The digest-keeping pull: the admission below verifies the signature
    // over the manifest THIS pull read, never over whatever the tag names
    // by the time the check asks.
    let pulled =
        delonix_oci::registry::pull_image_with_creds_full(images, reference, None, arch, None)?;
    super::scan::admit_pulled(images, reference, &pulled.manifest_digest, &pulled.image)?;
    Ok(delonix_oci::image::pulled_name(reference, &pulled.image))
}

/// Says that a local image is not this host's: it runs through an emulator, or
/// not at all, and nothing else in the output says why it is slow.
fn warn_other_architecture(reference: &str, img: &delonix_oci::Image) {
    let host = delonix_oci::image::host_arch_default();
    let of = &img.config.architecture;
    if !of.is_empty() && *of != host {
        eprintln!(
            "{}",
            super::po::tf(
                "warning: the local image '{reference}' is for linux/{of}, and this host is \
                 linux/{host} (`--pull always` fetches the host's, where the registry has it)",
                &[("reference", reference), ("of", of), ("host", &host)],
            )
        );
    }
}

/// Fold a Docker/Podman `--ipc`/`--pid` MODE string into the engine's
/// share-the-host boolean. `host` ⇒ true; `private`/empty/absent ⇒ keep the
/// explicit `--host-*` value; anything else is an actionable refusal.
fn ns_mode_shares_host(flag: &str, mode: Option<&str>, host_flag: bool) -> Result<bool> {
    match mode.map(str::trim) {
        None | Some("") | Some("private") => Ok(host_flag),
        Some("host") => Ok(true),
        Some(other) => Err(Error::Invalid(format!(
            "--{flag} {other}: unsupported — this engine shares a namespace only as `host` or \
             keeps it `private` (the default); to share one BETWEEN containers put them in a \
             `--pod`"
        ))),
    }
}

/// A `--mount` spec translated into the engine's own grammar.
enum MountFlag {
    /// A `-v` spec (`src:target[:ro]`).
    Volume(String),
    /// A `--tmpfs` entry (`target[:options]`).
    Tmpfs(String),
}

/// Translate a Docker/Podman `--mount` spec into the engine's `-v`/`--tmpfs`
/// grammar. Supports `type=bind|volume|tmpfs`, `source`/`src`,
/// `target`/`dst`/`destination`, `readonly`/`ro`, and `tmpfs-size`. An unknown
/// key or type is REFUSED (never silently ignored).
fn parse_mount_flag(spec: &str) -> Result<MountFlag> {
    let mut ty = "volume".to_string();
    let (mut source, mut target, mut tmpfs_size) = (None, None, None);
    let mut ro = false;
    for field in spec.split(',').filter(|f| !f.is_empty()) {
        let (k, v) = match field.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (field, None),
        };
        match k {
            "type" => ty = v.unwrap_or_default().to_string(),
            "source" | "src" => source = v.map(str::to_string),
            "target" | "dst" | "destination" => target = v.map(str::to_string),
            "readonly" | "ro" => ro = !matches!(v, Some("false") | Some("0")),
            "tmpfs-size" => tmpfs_size = v.map(str::to_string),
            // Accepted but not individually translated (the engine applies its
            // own defaults); listed so a typo in a REAL key still errors.
            "tmpfs-mode" | "bind-propagation" | "volume-opt" | "consistency" => {}
            other => {
                return Err(Error::Invalid(format!(
                    "--mount: unknown key '{other}' in '{spec}'"
                )))
            }
        }
    }
    let target =
        target.ok_or_else(|| Error::Invalid(format!("--mount: missing `target` in '{spec}'")))?;
    match ty.as_str() {
        "tmpfs" => Ok(MountFlag::Tmpfs(match tmpfs_size {
            Some(sz) => format!("{target}:size={sz}"),
            None => target,
        })),
        "bind" | "volume" => {
            let source = source.ok_or_else(|| {
                Error::Invalid(format!("--mount type={ty}: missing `source` in '{spec}'"))
            })?;
            let ro = if ro { ":ro" } else { "" };
            Ok(MountFlag::Volume(format!("{source}:{target}{ro}")))
        }
        other => Err(Error::Invalid(format!(
            "--mount: unsupported type '{other}' (bind|volume|tmpfs)"
        ))),
    }
}

fn run_opts_from_args(args: RunArgs, no_start: bool) -> Result<RunOpts> {
    let RunArgs {
        detach,
        interactive,
        tty,
        pull,
        platform,
        name,
        hostname,
        user,
        net,
        volumes,
        volumes_from,
        mounts_flag,
        publish,
        publish_all,
        privileged,
        entrypoint,
        workdir,
        rm,
        restart,
        devices,
        env,
        labels,
        label_file,
        annotations,
        memory,
        memory_reservation,
        memory_swap,
        pids_limit,
        stop_signal,
        stop_timeout,
        cpus,
        cpu_weight,
        cpu_shares,
        cpuset,
        kube_cgroup_parent,
        oom_score_adj,
        cpuset_mems,
        hugepage_limits,
        unified,
        io_weight,
        blkio_weight,
        device_read_bps,
        device_write_bps,
        device_read_iops,
        device_write_iops,
        read_only,
        init,
        umask,
        cgroupns,
        cap_add,
        cap_drop,
        allow_source,
        no_source_check,
        security_opt,
        apparmor,
        selinux,
        userns,
        no_userns,
        host_pid,
        host_ipc,
        pid_mode,
        ipc_mode,
        uts_mode,
        detect,
        secret,
        secret_files,
        config,
        config_files,
        env_file,
        env_file0,
        tmpfs,
        ulimit,
        dns,
        dns_search,
        dns_option,
        group_add,
        masked_path,
        readonly_path,
        sysctl,
        gpus,
        ip,
        network_alias,
        add_host,
        wait_healthy,
        wait_timeout,
        health_cmd,
        health_interval,
        health_timeout,
        health_retries,
        health_start_period,
        no_healthcheck,
        health_http,
        health_tcp,
        knows,
        knows_none,
        pod,
        pod_infra_pid,
        pod_shared_pid,
        net_bps,
        net_burst,
        log_driver,
        log_file,
        log_cri,
        cidfile,
        shm_size,
        image_command,
        namespace,
        expose,
    } = args;
    // First element is the image, the rest is the container command — the Docker
    // split that lets a container flag (`--config`, ...) ride after the image
    // without `run` stealing it. See the `image_command` field doc.
    let (image, command) = RunArgs::split_image_command(image_command)?;
    // `--pod <name>` (imperative join, Podman parity). The flag carries the POD
    // NAME, but every downstream user — `cmd_run`'s netns re-exec, the persisted
    // record, `start` — treats the `pod` field as the pod's NETNS name, which is
    // what `create_pod` stores (`pod_member_run_opts`). Translate once HERE, the
    // only CLI entry point into `RunOpts` (`create_pod` builds its members
    // through the domain helper, never this function), so the two paths agree.
    // Before this, the join opened a netns named after the pod (`wp`) instead of
    // the real one (`pod-wp`) and died with "Cannot open network namespace".
    //
    // A pod already defines its own network (`spec.network`), so `--pod` with an
    // explicit `--net <network>` is a contradiction, not a combination: refuse it
    // (Podman does the same) rather than let `--net` silently win — which it did,
    // in the `custom_net` branch of `cmd_run` that returns BEFORE the pod branch,
    // leaving the container on its own IP, never joined to the pod. `private`
    // (the default) and `host` are the modes a lone `--pod` carries (the member
    // joins the pod's netns either way), so only a NON-default `--net` — a custom
    // network, `none`, or `container:` — trips this.
    let pod = match pod {
        Some(name) => {
            if net != "host" && net != "private" {
                return Err(Error::Invalid(format!(
                    "--pod and --net '{net}' are mutually exclusive: a pod already defines its \
                     network (its `spec.network`). Run `--pod {name}` on its own — the container \
                     joins the pod's shared netns, with the pod's IP and ports."
                )));
            }
            Some(super::pod::pod_netns_name(&name))
        }
        None => None,
    };
    // `-i` keeps the operator's stdin attached to a foreground run
    // (`RunOpts::stdin_open`); without it the process reads `/dev/null`, as in
    // docker and podman. `-t` is NOT a no-op either: it is
    // carried to the engine, which synthesizes a pty for the foreground process
    // so `isatty(1)` holds even when the operator's stdout is a pipe (the one
    // limit `docs/cli-stability.md` used to document; see `tty` on `RunOpts`).
    // `--pull` is applied in the `Run`/`Create` dispatch (it needs the image
    // store), BEFORE this consumes `args`; here the field is just drained.
    let _ = (pull, platform);
    // Docker/Podman `--ipc`/`--pid` MODE flags fold into the engine's existing
    // `--host-ipc`/`--host-pid` booleans: `host` ⇒ share the host's, `private`
    // (the default) ⇒ its own. Any other mode (`container:<id>`, `shareable`,
    // `none`) is refused, never silently downgraded — `--pod` is the path for
    // sharing a namespace BETWEEN containers.
    let host_pid = ns_mode_shares_host("pid", pid_mode.as_deref(), host_pid)?;
    let host_ipc = ns_mode_shares_host("ipc", ipc_mode.as_deref(), host_ipc)?;
    let uts_host = ns_mode_shares_host("uts", uts_mode.as_deref(), false)?;
    // `--uts host` shares the host's UTS namespace, so no hostname may be set
    // (it would try to rename the host). Docker refuses the same combination.
    if uts_host && hostname.is_some() {
        return Err(Error::Invalid(
            "`--hostname` cannot be combined with `--uts host` (the container shares the host's \
             hostname, which it must not change)"
                .into(),
        ));
    }
    // Podman `--umask`: an OCTAL file-mode mask (`0077`, `027`, …). Parsed here,
    // refused loudly on a non-octal value instead of being silently ignored.
    let umask = match umask {
        None => None,
        Some(s) => {
            let digits = s.strip_prefix("0o").unwrap_or(&s);
            Some(u32::from_str_radix(digits, 8).map_err(|_| {
                Error::Invalid(format!(
                    "--umask '{s}' is not an octal mask (e.g. 0022, 0077)"
                ))
            })?)
        }
    };
    // Docker/Podman `--cgroupns=private|host`. `private` (the default) ⇒ its own
    // cgroup namespace; `host` ⇒ the host's view. Any other mode
    // (`container:<id>`) is refused, never silently downgraded.
    let cgroupns_host = match cgroupns.as_deref() {
        None | Some("private") => false,
        Some("host") => true,
        Some(other) => {
            return Err(Error::Invalid(format!(
                "--cgroupns '{other}' is not supported (use `private` or `host`)"
            )))
        }
    };
    // `--mount type=…,source=…,target=…` is Docker's explicit alternative to
    // `-v`. Translate each into the `-v` spec grammar (`src:target[:ro]`) or, for
    // `type=tmpfs`, into a `--tmpfs` entry — the same resolution path either way,
    // no second mount engine.
    let mut volumes = volumes;
    let mut tmpfs = tmpfs;
    for spec in &mounts_flag {
        match parse_mount_flag(spec)? {
            MountFlag::Volume(v) => volumes.push(v),
            MountFlag::Tmpfs(t) => tmpfs.push(t),
        }
    }
    // `--shm-size` reuses the tmpfs plumbing (same trick as compose): it is just
    // a tmpfs over `/dev/shm` with a `size=`. Appending it means the operator's
    // size is the top mount the container sees over the default 64 MiB.
    if let Some(sz) = shm_size {
        let bytes = delonix_volume::parse_size_bytes(&sz).ok_or_else(|| {
            Error::Invalid(format!(
                "--shm-size '{sz}' is not a size (e.g. 64m, 1g, 67108864)"
            ))
        })?;
        tmpfs.push(format!("/dev/shm:size={bytes},mode=1777"));
    }
    // Docker `--cpu-shares` is the same knob as `--cpu-weight` on a different
    // scale (2..=262144 against cgroup v2's 1..=10000). Convert and feed the
    // SAME `cpu.weight` write path; the native `--cpu-weight` takes precedence
    // when both are set.
    let cpu_weight = cpu_weight.or_else(|| cpu_shares.as_deref().map(cpu_shares_to_weight));
    // Docker `--blkio-weight` (10..=1000) is a plain alias of `--io-weight`:
    // its value passes straight through to `io.weight`, and `--io-weight` wins
    // when both are set.
    let io_weight = io_weight.or(blkio_weight);
    let health_net = parse_health_net(health_http.as_deref(), health_tcp, health_cmd.is_some())?;
    Ok(RunOpts {
        policy_hold: false,
        no_start,
        detach,
        tty,
        stdin_open: interactive,
        cidfile,
        name,
        hostname,
        user,
        net,
        namespace,
        expose,
        volumes,
        volumes_from,
        ports: publish,
        publish_all,
        privileged,
        entrypoint: entrypoint_argv(entrypoint),
        workdir,
        rm,
        restart,
        devices,
        env: with_env_file0(&env_file0, env)?,
        labels,
        label_file,
        annotations,
        image,
        command,
        quiet: false,
        memory,
        memory_reservation,
        memory_swap,
        pids_limit,
        stop_signal,
        stop_timeout,
        cpus,
        cpu_weight,
        cpuset,
        // No CLI flag: the group level comes in through the MANIFEST
        // (`cgroupParent`), which is what knows how to group workloads.
        cgroup_parent: None,
        kube_cgroup_parent,
        oom_score_adj,
        cpuset_mems,
        hugepage_limits,
        unified,
        io_weight,
        no_supervisor: false,
        io_max: compose_io_max(
            device_read_bps.as_deref(),
            device_write_bps.as_deref(),
            device_read_iops.as_deref(),
            device_write_iops.as_deref(),
        )
        .map_err(delonix_model::Error::Invalid)?,
        read_only,
        init,
        umask,
        cgroupns_host,
        cap_add,
        cap_drop,
        allow_source,
        no_source_check,
        security_opt,
        apparmor,
        selinux,
        userns,
        no_userns,
        host_pid,
        host_ipc,
        uts_host,
        detect,
        secret,
        secret_files,
        config,
        config_files,
        env_file,
        tmpfs,
        ulimit,
        dns,
        dns_search,
        dns_option,
        group_add,
        masked_path,
        readonly_path,
        sysctl,
        gpus,
        ip,
        network_alias,
        add_host,
        wait_healthy,
        wait_timeout,
        // `--no-healthcheck` WINS: it forces the continuous monitor off (so none
        // is ever spawned) regardless of any `--health-*` flag, and the record
        // flag below makes every image-HEALTHCHECK fallback short-circuit too.
        health: if no_healthcheck {
            None
        } else {
            health_opts(
                health_cmd,
                health_net,
                health_interval,
                health_timeout,
                health_retries,
                health_start_period,
            )
        },
        no_healthcheck,
        knows,
        knows_none,
        pod,
        pod_infra_pid,
        pod_shared_pid,
        pod_pidns_pid: None,
        net_bps,
        net_burst,
        log_driver,
        log_file,
        log_cri,
        attach: false,
        attach_stdin: false,
        attach_stdin_once: false,
    })
}

pub fn run(action: ContainerCmd) -> Result<()> {
    if let ContainerCmd::Init {
        dir,
        name,
        image,
        force,
        template,
        template_version,
        up,
        edge,
    } = action
    {
        return cmd_init(
            super::scaffold::Target::Container,
            dir,
            name,
            image,
            force,
            template,
            template_version,
            up,
            edge,
        );
    }
    let (images, store) = open_stores()?;
    match action {
        // Handled at the top of `run` (returns early).
        ContainerCmd::Init { .. } => unreachable!("handled above"),
        // `run` and `create` share every flag (the same `RunArgs`); the only
        // difference is `no_start` — `create` persists the record in `Created`
        // state and stops, `run` goes on to launch. See `run_opts_from_args`.
        ContainerCmd::Run(args) => {
            let image =
                apply_pull_policy(&images, args.image(), &args.pull, args.platform.as_deref())?;
            let mut opts = run_opts_from_args(args, false)?;
            opts.image = image;
            cmd_run(&images, &store, opts)
        }
        ContainerCmd::Create(args) => {
            let image =
                apply_pull_policy(&images, args.image(), &args.pull, args.platform.as_deref())?;
            let mut opts = run_opts_from_args(args, true)?;
            opts.image = image;
            cmd_run(&images, &store, opts)
        }
        ContainerCmd::Ps(PsArgs {
            all,
            quiet,
            output,
            namespace,
            size,
            credentials,
            reveal,
        }) => cmd_ps(
            &images,
            &store,
            all,
            quiet,
            output,
            namespace.as_deref(),
            PsColumns {
                size,
                credentials: credentials.then_some(reveal),
            },
        ),
        ContainerCmd::Start(StartArgs { ids }) => {
            for_each_id(&ids, |id| start_verb(&images, &store, id))
        }
        ContainerCmd::Stop(StopArgs { ids, time }) => for_each_id(&ids, |id| {
            // `-t` wins; absent it, the container's own `--stop-timeout`; absent
            // that, the engine default of 10s (Docker's grace semantics).
            let grace = time
                .or_else(|| find(&store, id).ok().and_then(|c| c.stop_timeout))
                .unwrap_or(10);
            cmd_stop(&store, id, grace)
        }),
        ContainerCmd::Kill(KillArgs { ids, signal }) => {
            for_each_id(&ids, |id| cmd_kill(&store, id, &signal))
        }
        ContainerCmd::Wait(WaitArgs { ids }) => for_each_id(&ids, |id| cmd_wait(&store, id)),
        ContainerCmd::Restart(RestartArgs { ids, time }) => {
            for_each_id(&ids, |id| cmd_restart(&images, &store, id, time))
        }
        ContainerCmd::Rename { id, new_name } => cmd_rename(&store, &id, &new_name),
        ContainerCmd::Port { id } => cmd_port(&store, &id),
        ContainerCmd::Rm(RmArgs {
            ids,
            force,
            namespace,
        }) => for_each_id(&ids, |id| {
            let q = resolve_rm_query(&store, id, namespace.as_deref());
            if rm_force_skips(force, find(&store, &q).err().as_ref()) {
                return Ok(());
            }
            cmd_rm(&images, &store, &q, force)
        }),
        ContainerCmd::Prune { force } => cmd_prune(&images, &store, force),
        ContainerCmd::Exec(ExecArgs {
            detach,
            interactive,
            tty,
            env,
            env_file,
            workdir,
            user,
            privileged,
            id_command,
        }) => {
            let (id, command) = ExecArgs::split_id_command(id_command)?;
            cmd_exec(
                &images,
                &store,
                &id,
                detach,
                interactive,
                tty,
                &env,
                &env_file,
                workdir.as_deref(),
                user.as_deref(),
                privileged,
                &command,
            )
        }
        ContainerCmd::Pause { ids } => for_each_id(&ids, |id| cmd_freeze(&store, id, true)),
        ContainerCmd::Unpause { ids } => for_each_id(&ids, |id| cmd_freeze(&store, id, false)),
        ContainerCmd::Commit { id, tag } => cmd_commit(&images, &store, &id, &tag),
        ContainerCmd::Healthcheck { id } => cmd_healthcheck(&images, &store, &id),
        ContainerCmd::Activate {
            id,
            timeout,
            install_units,
            uninstall_units,
            listen,
            exit_idle,
        } => cmd_activate(
            &images,
            &store,
            &id,
            timeout,
            install_units,
            uninstall_units,
            listen.as_deref(),
            exit_idle,
        ),
        ContainerCmd::Top { id } => cmd_top(&store, &id),
        ContainerCmd::Diff { id } => cmd_diff(&images, &store, &id),
        ContainerCmd::Export { id, output } => cmd_export(&images, &store, &id, output.as_deref()),
        ContainerCmd::Cp { src, dst } => cmd_cp(&images, &store, &src, &dst),
        ContainerCmd::Exists { id } => cmd_exists(&store, &id),
        ContainerCmd::Inspect { ids } => cmd_inspect(&store, &ids),
        ContainerCmd::Describe { ids } => cmd_describe(&store, &ids),
        ContainerCmd::Update {
            id,
            publish_add,
            publish_rm,
            volume_add,
            volume_rm,
            net_rate,
            net_burst,
            net_rate_clear,
            memory,
            cpus,
        } => cmd_update(
            &store,
            &id,
            UpdateOpts {
                publish_add,
                publish_rm,
                volume_add,
                volume_rm,
                net_rate,
                net_burst,
                net_rate_clear,
                memory,
                cpus,
            },
        ),
        ContainerCmd::Stats(StatsArgs { ids }) => cmd_stats(&store, &ids),
        ContainerCmd::Logs(LogsArgs {
            id,
            follow,
            tail,
            since,
            timestamps,
        }) => cmd_logs(
            &images,
            &store,
            &id,
            follow,
            tail,
            since.as_deref(),
            timestamps,
        ),
        ContainerCmd::Attach(AttachArgs { id, interactive }) => {
            cmd_attach(&images, &store, &id, interactive)
        }
        ContainerCmd::Apply { file } => {
            let path = manifest::resolve_path(file)?;
            let docs = manifest::load(&path)?;
            apply(&docs)
        }
        ContainerCmd::Mount { id } => cmd_mount(&images, &store, &id),
        ContainerCmd::Unmount { id } => cmd_unmount(&store, &id),
        ContainerCmd::Clone { id, new_name } => {
            cmd_clone(&images, &store, &id, new_name.as_deref())
        }
        ContainerCmd::Checkpoint { id } => cmd_checkpoint(&store, &id),
        ContainerCmd::Restore { id } => cmd_restore(&store, &id),
    }
}

/// Dry-run: the FLAT spec with every `#[serde(default)]` materialized.
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: ContainerSpec = container_spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

/// Dry-run: the Pod-shaped spec with defaults materialized (round-trips `PodSpec`).
pub fn pod_spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: PodSpec = manifest::spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    let (images, store) = open_stores()?;
    let governed = super::firewall::policy_targets(docs);
    for doc in manifest::of_kind(docs, k::CONTAINER) {
        let name = &doc.metadata.name;
        let hold = governed.contains(name.as_str());
        // The typo warning used to live here, before the early-continue below, so
        // that re-applying against an existing resource still showed it. It now
        // runs in `manifest::load` — which every path arrives at, including this
        // one — so it keeps that property AND gains `validate`/`plan`, which it
        // never had. See `manifest::spec_fields_for`.
        // A container name is unique on the node (like a pod's — see
        // `pod::check_pod_namespace`): re-applying in the SAME namespace is
        // idempotent, but the same name in ANOTHER namespace is a conflict, not
        // «already exists». Comparing only `c.name` made `kk@default` and
        // `kk@other` collide and apply rc 0 while the plan showed `+` (#824).
        let want_ns = doc.metadata.namespace.as_deref().unwrap_or("default");
        let ns_of = |c: &&delonix_compute::Container| -> String {
            if c.namespace.is_empty() {
                "default".into()
            } else {
                c.namespace.clone()
            }
        };
        let same_name: Vec<_> = store
            .list()?
            .into_iter()
            .filter(|c| &c.name == name)
            .collect();
        if same_name
            .iter()
            .any(|c| ns_of(&c).eq_ignore_ascii_case(want_ns))
        {
            println!("container/{name}: already exists, nothing to do");
            continue;
        }
        if let Some(other) = same_name.first() {
            return Err(Error::Conflict(format!(
                "container '{name}' already exists in namespace '{}'; a container name is unique on the node, so '{want_ns}' cannot reuse it",
                ns_of(&other)
            )));
        }
        let mut opts = doc_run_opts(doc)?;
        opts.policy_hold = hold;
        cmd_run(&images, &store, opts)?;
        println!("container/{name}: created");
    }
    Ok(())
}

/// What a `kind: Container` document asks `container run` for — the ONE
/// mapping from either shape of spec to [`RunOpts`].
///
/// `apply` runs it, and the pull-source guard (`cmd::gitops`, ADR-0021) reads
/// it to decide whether a document asks for host access. Two copies of this
/// mapping would let the guard approve a field the apply then honours
/// differently, so there is one.
pub(crate) fn doc_run_opts(doc: &ManifestDoc) -> Result<RunOpts> {
    let name = &doc.metadata.name;
    // Pod-shaped (k8s-like) when `spec.containers` is present; otherwise the
    // flat spec. The two shapes never mix.
    if doc.spec.get("containers").is_some() {
        let pod: PodSpec = manifest::spec_of(doc)?;
        let mut opts = pod_to_run_opts(name, doc.metadata.namespace.clone(), pod)?;
        opts.labels = with_metadata_labels(opts.labels, &doc.metadata.labels);
        return Ok(opts);
    }
    let spec: ContainerSpec = container_spec_of(doc)?;
    Ok(RunOpts {
        detach: spec.detach,
        name: Some(name.clone()),
        hostname: spec.hostname,
        user: spec.user,
        net: spec.network,
        namespace: doc.metadata.namespace.clone(),
        expose: spec.expose,
        volumes: spec.volumes,
        ports: spec.ports,
        privileged: spec.privileged,
        entrypoint: entrypoint_argv(spec.entrypoint),
        rm: false,
        restart: spec.restart.clone(),
        devices: spec.devices,
        env: spec.env,
        labels: with_metadata_labels(spec.labels, &doc.metadata.labels),
        image: spec.image,
        command: spec.command,
        quiet: false,
        memory: spec.memory,
        cpus: spec.cpus,
        cpu_weight: spec.cpu_weight,
        cpuset: spec.cpuset,
        cgroup_parent: spec.cgroup_parent.map(Into::into),
        io_weight: spec.io_weight,
        io_max: None,
        read_only: spec.read_only,
        cap_add: spec.cap_add,
        cap_drop: spec.cap_drop,
        security_opt: spec.security_opt,
        apparmor: spec.apparmor,
        selinux: spec.selinux,
        userns: spec.userns,
        host_pid: spec.host_pid,
        host_ipc: spec.host_ipc,
        detect: spec.detect,
        secret: spec.secret,
        secret_files: spec.secret_files,
        config: spec.config,
        config_files: spec.config_files,
        env_file: spec.env_file,
        tmpfs: spec.tmpfs,
        ulimit: spec.ulimit,
        sysctl: spec.sysctl,
        gpus: spec.gpus,
        network_alias: spec.network_alias,
        add_host: spec.add_host,
        knows: spec.knows,
        net_bps: spec.net_bps,
        net_burst: spec.net_burst,
        log_driver: spec.log_driver,
        ..Default::default()
    })
}

/// A flat `kind: Container` rewritten in the Pod shape (ADR-0123 D1).
pub(crate) enum FlatToPod {
    /// The spec of a one-member Pod, and the spec-level labels to fold into
    /// `metadata.labels` (a Pod's members take their labels from there).
    Pod {
        spec: serde_yaml::Mapping,
        labels: std::collections::BTreeMap<String, String>,
    },
    /// Fields with no place in a Pod, each with why: the document is left as
    /// it was written, still loading as a Container.
    Kept(Vec<String>),
}

/// The flat spec mapped field by field onto `spec.containers[0]` and the
/// pod-level fields, through the same keys [`pod_to_run_opts`] reads back — so
/// the converted file runs with the options the flat one ran with, which the
/// test `a_flat_container_runs_the_same_as_its_pod` measures. A field with no
/// such key is not approximated: it is named in [`FlatToPod::Kept`].
pub(crate) fn flat_to_pod_shape(doc: &ManifestDoc) -> Result<FlatToPod> {
    use serde_yaml::{Mapping, Value};
    let s = container_spec_of(doc)?;
    let mut kept: Vec<String> = Vec::new();
    let mut keep = |field: &str, why: String| kept.push(format!("{field}: {why}"));
    let str_list = |v: &[String]| Value::Sequence(v.iter().map(|x| x.as_str().into()).collect());
    let put = |m: &mut Mapping, k: &str, v: Value| {
        m.insert(k.into(), v);
    };

    let mut c = Mapping::new();
    put(&mut c, "image", s.image.as_str().into());
    match s.entrypoint.as_deref() {
        Some("") => keep(
            "entrypoint",
            super::po::t("an empty entrypoint clears the image's, and a Pod's `command: []` means \"the image's\"").into(),
        ),
        Some(e) => put(&mut c, "command", str_list(&[e.to_string()])),
        None => {}
    }
    if !s.command.is_empty() {
        put(&mut c, "args", str_list(&s.command));
    }
    let mut env = Vec::new();
    for e in &s.env {
        match e.split_once('=') {
            Some((k, v)) => {
                let mut m = Mapping::new();
                put(&mut m, "name", k.into());
                put(&mut m, "value", v.into());
                env.push(Value::Mapping(m));
            }
            None => keep(
                "env",
                super::po::tf(
                    "`{entry}` has no value; a Pod's env names one",
                    &[("entry", e)],
                ),
            ),
        }
    }
    if !env.is_empty() {
        put(&mut c, "env", Value::Sequence(env));
    }
    let mut env_from = Vec::new();
    for (key, names) in [("secretRef", &s.secret), ("configMapRef", &s.config)] {
        for n in names {
            let mut r = Mapping::new();
            put(&mut r, "name", n.as_str().into());
            let mut m = Mapping::new();
            put(&mut m, key, Value::Mapping(r));
            env_from.push(Value::Mapping(m));
        }
    }
    if !env_from.is_empty() {
        put(&mut c, "envFrom", Value::Sequence(env_from));
    }
    if !s.env_file.is_empty() {
        keep(
            "envFile",
            super::po::t("it reads a file on the node; a Pod names a `kind: Secret` or `kind: Config` in `envFrom`").into(),
        );
    }

    let mut ports = Vec::new();
    for p in &s.ports {
        let expanded = match delonix_sdn::expand_publish_range(p) {
            Ok(v) => v,
            Err(e) => {
                keep("ports", e.to_string());
                continue;
            }
        };
        for one in expanded {
            match delonix_sdn::parse_publish_addr(&one) {
                Ok((ip, host, cont, proto)) => {
                    let mut m = Mapping::new();
                    put(
                        &mut m,
                        "containerPort",
                        Value::Number(cont.parse::<u16>().unwrap_or(0).into()),
                    );
                    put(
                        &mut m,
                        "hostPort",
                        Value::Number(host.parse::<u16>().unwrap_or(0).into()),
                    );
                    put(&mut m, "protocol", proto.to_uppercase().into());
                    if let Some(ip) = ip {
                        put(&mut m, "hostIP", ip.into());
                    }
                    ports.push(Value::Mapping(m));
                }
                Err(e) => keep("ports", e.to_string()),
            }
        }
    }
    if !ports.is_empty() {
        put(&mut c, "ports", Value::Sequence(ports));
    }

    // Volumes: a named volume is the claim of the same name, a host path a
    // `hostPath`, a tmpfs an `emptyDir` in memory — the three branches
    // `container_to_run_opts` reads back.
    let (mut volumes, mut mounts) = (Vec::<Value>::new(), Vec::<Value>::new());
    let mut named = std::collections::BTreeSet::new();
    let mount = |name: &str, path: &str, ro: bool| {
        let mut m = Mapping::new();
        m.insert("name".into(), name.into());
        m.insert("mountPath".into(), path.into());
        if ro {
            m.insert("readOnly".into(), true.into());
        }
        Value::Mapping(m)
    };
    for (i, v) in s.volumes.iter().enumerate() {
        let parts: Vec<&str> = v.splitn(3, ':').collect();
        let (src, dst, ro) = match parts.as_slice() {
            [src, dst] => (*src, *dst, false),
            [src, dst, "ro"] => (*src, *dst, true),
            [src, dst, "rw"] => (*src, *dst, false),
            _ => {
                keep(
                    "volumes",
                    super::po::tf(
                        "`{entry}`: only `source:/target[:ro]` has a Pod form",
                        &[("entry", v)],
                    ),
                );
                continue;
            }
        };
        let name = if src.starts_with('/') {
            let name = format!("host-{i}");
            let mut hp = Mapping::new();
            put(&mut hp, "path", src.into());
            let mut vol = Mapping::new();
            put(&mut vol, "name", name.as_str().into());
            put(&mut vol, "hostPath", Value::Mapping(hp));
            volumes.push(Value::Mapping(vol));
            name
        } else {
            if named.insert(src.to_string()) {
                let mut claim = Mapping::new();
                put(&mut claim, "claimName", src.into());
                let mut vol = Mapping::new();
                put(&mut vol, "name", src.into());
                put(&mut vol, "persistentVolumeClaim", Value::Mapping(claim));
                volumes.push(Value::Mapping(vol));
            }
            src.to_string()
        };
        mounts.push(mount(&name, dst, ro));
    }
    for (i, t) in s.tmpfs.iter().enumerate() {
        if t.contains(':') {
            keep(
                "tmpfs",
                super::po::tf(
                    "`{entry}`: a Pod's memory `emptyDir` takes no mount options",
                    &[("entry", t)],
                ),
            );
            continue;
        }
        let name = format!("tmpfs-{i}");
        let mut ed = Mapping::new();
        put(&mut ed, "medium", "Memory".into());
        let mut vol = Mapping::new();
        put(&mut vol, "name", name.as_str().into());
        put(&mut vol, "emptyDir", Value::Mapping(ed));
        volumes.push(Value::Mapping(vol));
        mounts.push(mount(&name, t, false));
    }
    if !mounts.is_empty() {
        put(&mut c, "volumeMounts", Value::Sequence(mounts));
    }

    let mut res = Mapping::new();
    let mut limits = Mapping::new();
    if let Some(m) = &s.memory {
        put(&mut limits, "memory", m.as_str().into());
    }
    if let Some(cpu) = &s.cpus {
        put(&mut limits, "cpu", cpu.as_str().into());
    }
    if !limits.is_empty() {
        put(&mut res, "limits", Value::Mapping(limits));
    }
    for (key, v) in [
        ("cpuWeight", &s.cpu_weight),
        ("cpuset", &s.cpuset),
        ("ioWeight", &s.io_weight),
    ] {
        if let Some(v) = v {
            put(&mut res, key, v.as_str().into());
        }
    }
    if !res.is_empty() {
        put(&mut c, "resources", Value::Mapping(res));
    }

    let mut sc = Mapping::new();
    if s.privileged {
        put(&mut sc, "privileged", true.into());
    }
    if let Some(u) = &s.user {
        let ids = match u.split_once(':') {
            Some((u, g)) => u.parse::<i64>().ok().zip(g.parse::<i64>().ok().map(Some)),
            None => u.parse::<i64>().ok().map(|u| (u, None)),
        };
        match ids {
            Some((uid, gid)) => {
                put(&mut sc, "runAsUser", Value::Number(uid.into()));
                if let Some(gid) = gid {
                    put(&mut sc, "runAsGroup", Value::Number(gid.into()));
                }
            }
            None => keep(
                "user",
                super::po::tf(
                    "`{user}` is a name; a Pod takes the numeric `runAsUser` and `runAsGroup`",
                    &[("user", u)],
                ),
            ),
        }
    }
    if s.read_only {
        put(&mut sc, "readOnlyRootFilesystem", true.into());
    }
    if !s.cap_add.is_empty() || !s.cap_drop.is_empty() {
        let mut caps = Mapping::new();
        if !s.cap_add.is_empty() {
            put(&mut caps, "add", str_list(&s.cap_add));
        }
        if !s.cap_drop.is_empty() {
            put(&mut caps, "drop", str_list(&s.cap_drop));
        }
        put(&mut sc, "capabilities", Value::Mapping(caps));
    }
    match s.apparmor.as_deref() {
        None => {}
        Some("") => keep(
            "apparmor",
            super::po::t("empty: name a profile, or `unconfined`").into(),
        ),
        Some(p) => {
            let mut m = Mapping::new();
            if p == "unconfined" {
                put(&mut m, "type", "Unconfined".into());
            } else {
                put(&mut m, "type", "Localhost".into());
                put(&mut m, "localhostProfile", p.into());
            }
            put(&mut sc, "appArmorProfile", Value::Mapping(m));
        }
    }
    if let Some(ctx) = &s.selinux {
        let parts: Vec<&str> = ctx.splitn(4, ':').collect();
        if parts.len() == 4 && parts.iter().all(|p| !p.trim().is_empty()) {
            let mut m = Mapping::new();
            for (k, v) in ["user", "role", "type", "level"].iter().zip(parts) {
                put(&mut m, k, v.into());
            }
            put(&mut sc, "seLinuxOptions", Value::Mapping(m));
        } else {
            keep(
                "selinux",
                super::po::tf(
                    "`{ctx}` is not a complete `user:role:type:level` context",
                    &[("ctx", ctx)],
                ),
            );
        }
    }
    if !sc.is_empty() {
        put(&mut c, "securityContext", Value::Mapping(sc));
    }
    if !s.security_opt.is_empty() {
        put(&mut c, "securityOpt", str_list(&s.security_opt));
    }
    if !s.devices.is_empty() {
        put(&mut c, "devices", str_list(&s.devices));
    }
    if let Some(g) = &s.gpus {
        put(&mut c, "gpus", g.as_str().into());
    }
    if !s.ulimit.is_empty() {
        put(&mut c, "ulimit", str_list(&s.ulimit));
    }
    if let Some(d) = &s.log_driver {
        put(&mut c, "logDriver", d.as_str().into());
    }

    let mut spec = Mapping::new();
    put(
        &mut spec,
        "containers",
        Value::Sequence(vec![Value::Mapping(c)]),
    );
    if !volumes.is_empty() {
        put(&mut spec, "volumes", Value::Sequence(volumes));
    }
    // A Pod is always its own netns: on a custom network, on that network;
    // otherwise on the default bridge, which is what a Container's `private`
    // (its own netns, NAT out) comes to. The host's netns, no network at all
    // and another container's netns are not a Pod's to take.
    match s.network.as_str() {
        "private" => {}
        "host" | "none" => keep(
            "network",
            super::po::tf(
                "`{net}`: a Pod always has its own network namespace, on the default bridge or a custom network",
                &[("net", &s.network)],
            ),
        ),
        n if n.starts_with("container:") => keep(
            "network",
            super::po::tf(
                "`{net}`: a Pod always has its own network namespace, on the default bridge or a custom network",
                &[("net", &s.network)],
            ),
        ),
        n => put(&mut spec, "network", n.into()),
    }
    // Always written: a Container defaults to `no`, a Pod to `Always`.
    let restart = match s.restart.as_str() {
        "no" => "Never",
        "always" => "Always",
        "on-failure" => "OnFailure",
        other => other,
    };
    put(&mut spec, "restartPolicy", restart.into());
    if let Some(h) = &s.hostname {
        put(&mut spec, "hostname", h.as_str().into());
    }
    if let Some(e) = s.expose {
        put(&mut spec, "expose", Value::Number(e.into()));
    }
    if !s.detach {
        keep(
            "detach",
            super::po::t(
                "`false` runs it in the foreground; a Pod's members always run in the background",
            )
            .into(),
        );
    }
    if s.secret_files {
        put(&mut spec, "secretFiles", true.into());
    }
    if s.config_files {
        put(&mut spec, "configFiles", true.into());
    }
    let mut aliases: Vec<(String, Vec<String>)> = Vec::new();
    for h in &s.add_host {
        match delonix_compute::pod::parse_add_host(h) {
            Ok((name, ip)) => match aliases.iter_mut().find(|(i, _)| *i == ip) {
                Some((_, names)) => names.push(name),
                None => aliases.push((ip, vec![name])),
            },
            Err(e) => keep("addHost", e),
        }
    }
    if !aliases.is_empty() {
        let list = aliases
            .into_iter()
            .map(|(ip, names)| {
                let mut m = Mapping::new();
                m.insert("ip".into(), ip.into());
                m.insert("hostnames".into(), str_list(&names));
                Value::Mapping(m)
            })
            .collect();
        put(&mut spec, "hostAliases", Value::Sequence(list));
    }
    if s.host_pid {
        put(&mut spec, "hostPID", true.into());
    }
    if s.host_ipc {
        put(&mut spec, "hostIPC", true.into());
    }
    if s.userns {
        put(&mut spec, "hostUsers", false.into());
    }
    if let Some(cg) = &s.cgroup_parent {
        put(
            &mut spec,
            "cgroupParent",
            serde_yaml::to_value(cg).map_err(|e| Error::Invalid(e.to_string()))?,
        );
    }
    let mut sysctls = Vec::new();
    for x in &s.sysctl {
        match x.split_once('=') {
            Some((k, v)) => {
                let mut m = Mapping::new();
                put(&mut m, "name", k.into());
                put(&mut m, "value", v.into());
                sysctls.push(Value::Mapping(m));
            }
            None => keep(
                "sysctl",
                super::po::tf("`{entry}` has no value", &[("entry", x)]),
            ),
        }
    }
    if !sysctls.is_empty() {
        let mut m = Mapping::new();
        put(&mut m, "sysctls", Value::Sequence(sysctls));
        put(&mut spec, "securityContext", Value::Mapping(m));
    }
    if !s.network_alias.is_empty() {
        put(&mut spec, "networkAlias", str_list(&s.network_alias));
    }
    // An empty flat list resolves anything; a Pod says that by leaving
    // `knows` out (an empty Pod list resolves nothing).
    if !s.knows.is_empty() {
        put(&mut spec, "knows", str_list(&s.knows));
    }
    if let Some(b) = &s.net_bps {
        put(&mut spec, "netBps", b.as_str().into());
    }
    if let Some(b) = &s.net_burst {
        put(&mut spec, "netBurst", b.as_str().into());
    }

    if s.detect {
        keep(
            "detect",
            super::po::t(
                "a diagnosis run, not desired state: use `delonix container run --detect`",
            )
            .into(),
        );
    }
    if s.credentials.is_some() {
        keep(
            "credentials",
            super::po::t("a Pod has no per-container login block yet").into(),
        );
    }
    let mut labels = std::collections::BTreeMap::new();
    for l in &s.labels {
        match l.split_once('=') {
            Some((k, v)) => match doc.metadata.labels.get(k) {
                Some(meta) if meta != v => keep(
                    "labels",
                    super::po::tf(
                        "`{key}` is also a metadata label, with another value",
                        &[("key", k)],
                    ),
                ),
                _ => {
                    labels.insert(k.to_string(), v.to_string());
                }
            },
            None => keep(
                "labels",
                super::po::tf("`{entry}` has no value", &[("entry", l)]),
            ),
        }
    }
    Ok(if kept.is_empty() {
        FlatToPod::Pod { spec, labels }
    } else {
        FlatToPod::Kept(kept)
    })
}

/// `--user <uid[:gid]|name[:group]>` resolved against the image rootfs
/// ([`delonix_oci::rootfs_user`]), worded for the terminal.
fn resolve_run_user(rootfs: &str, spec: &str) -> Result<(u32, Option<u32>)> {
    delonix_oci::rootfs_user::resolve_user(std::path::Path::new(rootfs), spec)
        .map_err(user_lookup_error)
}

/// A `--user` the image cannot satisfy, in the operator's language.
fn user_lookup_error(e: delonix_oci::rootfs_user::UserLookupError) -> Error {
    use delonix_oci::rootfs_user::UserLookupError;
    Error::Invalid(match e {
        UserLookupError::EmptyUser => super::po::t("--user: empty user").into(),
        UserLookupError::NoSuchUser(user) => super::po::tf(
            "--user: user '{user}' does not exist in the image (/etc/passwd)",
            &[("user", &user)],
        ),
        UserLookupError::NoSuchGroup(group) => super::po::tf(
            "--user: group '{group}' does not exist in the image (/etc/group)",
            &[("group", &group)],
        ),
    })
}

/// Parses one `--device-*-bps`/`--device-*-iops` value into a plain number.
///
/// Docker's syntax is `<device>:<rate>` (`/dev/sda:10mb`). The device part is
/// accepted and IGNORED, on purpose: a container's writes can only ever reach
/// the disk backing the store, so there is exactly one device to limit and
/// letting the user name a different one would accept an instruction the engine
/// cannot honour. Bare `10mb` — the useful form here — works too.
///
/// Sizes take the same binary suffixes as `-m` (`k`/`m`/`g`/`t`, optional
/// trailing `b`). IOPS values are plain counts.
pub(crate) fn parse_io_rate(spec: &str, is_bytes: bool) -> std::result::Result<u64, String> {
    // Drop a leading `<device>:` if present. Split from the RIGHT so a device
    // path containing ':' can't eat the rate.
    let raw = match spec.rsplit_once(':') {
        Some((dev, rate)) if dev.starts_with('/') || dev.contains(':') => rate,
        _ => spec,
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(format!("empty I/O rate in {spec:?}"));
    }
    if !is_bytes {
        return raw
            .parse::<u64>()
            .map_err(|_| format!("invalid IOPS value {raw:?} (expected a plain number)"));
    }
    let lower = raw.to_ascii_lowercase();
    let body = lower.strip_suffix('b').unwrap_or(&lower);
    let (num, mult) = match body.chars().last() {
        Some('k') => (&body[..body.len() - 1], 1024u64),
        Some('m') => (&body[..body.len() - 1], 1024 * 1024),
        Some('g') => (&body[..body.len() - 1], 1024 * 1024 * 1024),
        Some('t') => (&body[..body.len() - 1], 1024u64.pow(4)),
        _ => (body, 1),
    };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid size {raw:?} (use e.g. 10mb, 1g)"))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(format!("I/O rate must be positive: {raw:?}"));
    }
    let bytes = n * mult as f64;
    // Same overflow guard as `parse_size_bytes`: `as u64` on f64 SATURATES, so
    // an absurd value would become u64::MAX — a limit that reads as set and is
    // no limit at all.
    if bytes >= u64::MAX as f64 {
        return Err(format!("I/O rate does not fit in 64 bits: {raw:?}"));
    }
    Ok(bytes as u64)
}

/// Composes the four `--device-*` flags into the value half of a cgroup-v2
/// `io.max` line (`rbps=… wbps=… riops=… wiops=…`). `None` when none was given.
///
/// The engine prepends the store device's `major:minor` — see
/// `delonix_linux`'s `slice_io_device`.
pub(crate) fn compose_io_max(
    read_bps: Option<&str>,
    write_bps: Option<&str>,
    read_iops: Option<&str>,
    write_iops: Option<&str>,
) -> std::result::Result<Option<String>, String> {
    let mut parts = Vec::new();
    for (flag, key, val, bytes) in [
        ("--device-read-bps", "rbps", read_bps, true),
        ("--device-write-bps", "wbps", write_bps, true),
        ("--device-read-iops", "riops", read_iops, false),
        ("--device-write-iops", "wiops", write_iops, false),
    ] {
        if let Some(v) = val {
            let n = parse_io_rate(v, bytes).map_err(|e| format!("{flag}: {e}"))?;
            parts.push(format!("{key}={n}"));
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join(" ")))
}

/// The argv a single-string entrypoint override denotes. `--entrypoint` takes
/// ONE string, exactly as `docker run --entrypoint` does — neither splits it on
/// spaces, so a program whose path contains a space still works and the extra
/// argv elements are the COMMAND. That one string is therefore a one-element
/// argv, and the empty string is the documented "clear the image's ENTRYPOINT",
/// i.e. an argv of nothing.
///
/// Callers that genuinely have an argv (the Docker API's `Entrypoint` array,
/// compose's `entrypoint:`) build `RunOpts.entrypoint` directly and must NOT
/// come through here. PURE.
fn entrypoint_argv(flag: Option<String>) -> Option<Vec<String>> {
    flag.map(|e| if e.is_empty() { Vec::new() } else { vec![e] })
}

/// Reads `--env-file0` files (NUL-separated `KEY=VAL`, the `/proc/<pid>/environ`
/// format) and puts their entries BEFORE the `-e` values, so an explicit `-e`
/// still overrides. An entry without `KEY=` is refused, not skipped: a variable
/// that silently does not arrive is how a pod dies later for an unrelated-looking
/// reason.
fn with_env_file0(files: &[String], env: Vec<String>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for f in files {
        let bytes =
            std::fs::read(f).map_err(|e| Error::Invalid(format!("--env-file0 {f}: {e}")))?;
        out.extend(delonix_compute::run::parse_env0(&bytes, f)?);
    }
    out.extend(env);
    Ok(out)
}

pub(crate) use delonix_compute::RunOpts;

/// Applies a container's anti-spoofing grants to the port its attach just
/// pinned: extra source prefixes, or the check switched off. Each use is
/// written to the event log — the opt-out is exceptional and must leave a trail.
/// Nothing to do (and nothing logged) for a container with neither.
fn apply_source_overrides(id: &str, name: &str, prefixes: &[String], off: bool) -> Result<()> {
    let root = super::util::state_root();
    if off {
        infra::spoof_off(id)?;
        delonix_node::events::emit(&root, "container", "source-check-off", id, name, None);
    } else if !prefixes.is_empty() {
        infra::spoof_allow(id, prefixes)?;
        delonix_node::events::emit(
            &root,
            "container",
            "source-prefixes-allowed",
            id,
            name,
            Some(&prefixes.join(",")),
        );
    }
    Ok(())
}

/// Refuses `--namespace <ns>` when the kernel is not filtering intra-bridge
/// traffic — the precondition namespace isolation silently depends on (see the
/// `br_netfilter` section of AGENTS.md: isolation is INERT without it, measured
/// 2026-08-12). Without the module (or with `bridge-nf-call-iptables=0`),
/// every rule installs, `stack ls` and the firewall listing report success,
/// and a container in a DIFFERENT namespace on the same bridge is reachable
/// anyway — a security property that reads as applied while it does nothing.
///
/// # Why this is a refusal now, and was a warning before
///
/// Owner's decision D5 of the maturity plan (in `docs/discovery/`)
/// (2026-10-02): the warning let `run` exit 0 on a tenant boundary that did
/// not exist, the same shape the cgroup-limit preflight already refuses
/// (DX-6305, exit 69). `DELONIX_ALLOW_UNENFORCED_ISOLATION=1` keeps the old
/// behaviour — a loud warning and the workload runs — for a host where the
/// fix is not in the operator's hands yet.
///
/// "Could not ask" (holder unreachable or too old) is not "it is off": that
/// answer stays silent, same discipline as `infra::network_routes_live`.
pub(crate) fn refuse_if_namespace_isolation_inert(namespace: &str) -> Result<()> {
    isolation_verdict(
        namespace,
        infra::br_netfilter_active().ok(),
        allow_unenforced_isolation(),
    )
}

/// The valve of [`refuse_if_namespace_isolation_inert`]. Only `1` opens it: a
/// typo must not quietly turn a refusal back into a warning.
fn allow_unenforced_isolation() -> bool {
    std::env::var("DELONIX_ALLOW_UNENFORCED_ISOLATION").as_deref() == Ok("1")
}

/// The pure decision behind [`refuse_if_namespace_isolation_inert`]:
/// `filtering` is `None` when the host could not be asked.
fn isolation_verdict(namespace: &str, filtering: Option<bool>, allow: bool) -> Result<()> {
    if namespace.is_empty() || namespace == "default" || filtering != Some(false) {
        return Ok(());
    }
    let why = super::po::tf(
        "--namespace '{namespace}' would not be enforced: this host is not filtering bridge traffic (br_netfilter not loaded, or net.bridge.bridge-nf-call-iptables=0), so isolation between namespaces on the SAME network would report success and block nothing. Fix: modprobe br_netfilter && sysctl -w net.bridge.bridge-nf-call-iptables=1 net.bridge.bridge-nf-call-ip6tables=1 (persist via /etc/modules-load.d and /etc/sysctl.d, or `install.sh --tune`); or DELONIX_ALLOW_UNENFORCED_ISOLATION=1 to run without isolation on purpose",
        &[("namespace", namespace)],
    );
    if allow {
        super::output::warn(&why);
        return Ok(());
    }
    Err(Error::coded(6305, Error::Unavailable(why)))
}

/// The name the operator gave, which is what a policy rules on: `:latest` pulled
/// for another architecture is still `:latest`.
fn named_image(image: &str) -> &str {
    delonix_oci::image::split_platform_tag(image).map_or(image, |(name, _)| name)
}

pub(crate) fn check_stop_signal(option: &str, s: &str) -> Result<()> {
    let n = parse_signal(s).map_err(|e| Error::Invalid(format!("{option}: {e}")))?;
    if !(1..=64).contains(&n) {
        return Err(Error::Invalid(format!("{option} {s}: no such signal")));
    }
    Ok(())
}

/// The options whose value only this host can judge (see
/// `delonix_compute::preflight` for the ones it need not be asked about).
fn refuse_unusable_options(opts: &RunOpts) -> Result<()> {
    if let Some(s) = opts.stop_signal.as_deref().filter(|s| !s.is_empty()) {
        check_stop_signal("--stop-signal", s)?;
    }
    runtime::check_devices(&opts.devices)?;
    runtime::check_sysctls(&opts.sysctl, opts.net == "host", opts.host_ipc)?;
    // The kubelet's numbers are its own, and the node it asks may be smaller.
    if opts.kube_cgroup_parent.is_none() {
        runtime::check_memory_swap(opts.memory.as_deref(), opts.memory_swap.as_deref())?;
        runtime::check_cpus(opts.cpus.as_deref(), runtime::online_cpus())?;
    }
    Ok(())
}

/// Refuses `-m`/`--cpus`/`--cpu-weight` when this session has no real cgroup2
/// delegation, instead of accepting the flag and letting the kernel ignore it.
///
/// # Why this is a refusal now, and was a warning before
///
/// `cgroup_limits_apply()` already told the truth here — it just never
/// stopped anything. A container created without delegation runs with
/// `memory.max=max`/`cpu.max=max` regardless of `-m 128M`, and the `run`
/// command still exits 0. That is not a best-effort limit, it is a limit that
/// does not exist while claiming success — the exact shape of silent failure
/// this engine refuses everywhere else (`ingress ls` used to say `allow` for a
/// blocked port; this is the same mistake on the cgroup side).
///
/// # Scope, deliberately narrow
///
/// `cgroup_limits_apply()` proves delegation of the base that `memory`/`cpu`/
/// `pids` share (a `Delegate=yes` scope typically hands over exactly those
/// three). It says nothing about `cpuset`/`io`, which this host's own
/// `user@.service` routinely does NOT delegate even when `memory`/`cpu` are
/// fine — see this repo's own measurement of that split (AGENTS.md, "cgroup
/// delegation: cpu fatal, cpuset/io optional"). Refusing `--cpuset`/
/// `--io-weight`/`--device-*` on the same signal would be
/// inventing a precision this probe was never built to have, and would refuse
/// requests this host can actually satisfy. Those have their own
/// controller-specific probe: [`preflight_controller_limits`].
///
/// # Escape hatch
///
/// `DELONIX_ALLOW_UNENFORCED_LIMITS=1` runs anyway, loudly. Same shape as
/// `DELONIX_FORWARD_POLICY=accept`/`DELONIX_ENABLE_IPV6=1` elsewhere in this
/// engine: a deliberate, visible opt-out, never a silent one.
fn preflight_resource_limits(opts: &RunOpts) -> Result<()> {
    let asked = opts.memory.is_some() || opts.cpus.is_some() || opts.cpu_weight.is_some();
    let escape_hatch = std::env::var_os("DELONIX_ALLOW_UNENFORCED_LIMITS").is_some();
    resource_limits_decision(asked, runtime::cgroup_limits_apply(), escape_hatch)
}

/// The decision `preflight_resource_limits` makes, pulled out pure so it can
/// be tested against the three states (not asked / asked-and-delegated /
/// asked-and-not) without a real cgroup2 tree.
fn resource_limits_decision(asked: bool, delegated: bool, escape_hatch: bool) -> Result<()> {
    if !asked || delegated {
        return Ok(());
    }
    if escape_hatch {
        eprintln!(
            "{}",
            super::po::t(
                "warning: -m/--cpus/--cpu-weight were requested but this session has \
                 no cgroup2 delegation, so the kernel will not see them — continuing \
                 unenforced because DELONIX_ALLOW_UNENFORCED_LIMITS is set"
            )
        );
        return Ok(());
    }
    Err(delonix_model::Error::Unavailable(
        super::po::t(
            "-m/--cpus/--cpu-weight were requested but this session has no cgroup2 \
             delegation, so the kernel would never see them — the container would run \
             unlimited while this command reports success. Fix: systemd-run --user \
             --scope -p Delegate=yes -- delonix container run ... (see `delonix system \
             doctor`), or set DELONIX_ALLOW_UNENFORCED_LIMITS=1 to run unenforced anyway.",
        )
        .to_string(),
    ))
}

/// Refuses `--cpuset`, `--io-weight` and `--device-read/write-bps/iops` when
/// the cgroup this container would run in does not have the controller they
/// need — the same refusal `-m`/`--cpus` already get, asked per controller.
///
/// # Why a refusal, and why its own probe
///
/// Measured 2026-09-27 on a host whose `user@1000.service` delegates `cpu memory
/// pids`: `container run --device-write-bps 5mb` wrote at 1.6 GB/s and exited 0,
/// with a warning that pointed at `systemd-run --user --scope -p Delegate=yes` —
/// which, run for real, still wrote at 1.2 GB/s. A scope can only receive
/// controllers its parent has, and `user@.service` has no `io` to pass down. A
/// limit nobody enforces, reported as success, with a remedy that does not
/// remedy: the shape `preflight_resource_limits` closed for `-m`.
///
/// `cgroup_limits_apply()` cannot answer this — it proves delegation of the
/// base, and a base delegating `cpu memory pids` passes it. So this asks
/// [`runtime::leaf_controllers`], which reads what a leaf would really get, and
/// only when one of these flags was given: nothing asked, nothing probed.
///
/// # Escape hatch
///
/// The same `DELONIX_ALLOW_UNENFORCED_LIMITS` as `-m`/`--cpus`: one switch for
/// «I know the kernel will not see my limits», not one per controller.
fn preflight_controller_limits(opts: &RunOpts) -> Result<()> {
    let wanted = controllers_wanted(opts);
    if wanted.is_empty() {
        return Ok(());
    }
    let escape_hatch = std::env::var_os("DELONIX_ALLOW_UNENFORCED_LIMITS").is_some();
    controller_limits_decision(
        &wanted,
        &runtime::leaf_controllers(),
        runtime::is_rootless(),
        escape_hatch,
    )
}

/// The cgroup controllers the flags in `opts` need. `-m`/`--cpus`/
/// `--cpu-weight` are not here: [`preflight_resource_limits`] owns them.
fn controllers_wanted(opts: &RunOpts) -> Vec<&'static str> {
    let mut wanted = Vec::new();
    if opts.cpuset.is_some() {
        wanted.push("cpuset");
    }
    if opts.io_weight.is_some() || opts.io_max.is_some() {
        wanted.push("io");
    }
    wanted
}

/// The decision `preflight_controller_limits` makes, pure so the refusal is
/// tested without a cgroup2 tree — including the one that must not come back:
/// a warning and exit 0.
fn controller_limits_decision(
    wanted: &[&'static str],
    have: &[String],
    rootless: bool,
    escape_hatch: bool,
) -> Result<()> {
    let missing: Vec<&str> = wanted
        .iter()
        .copied()
        .filter(|c| !have.iter().any(|h| h == c))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let flags = missing
        .iter()
        .flat_map(|c| runtime::flags_of_controller(c).iter().copied())
        .collect::<Vec<_>>()
        .join(", ");
    let controllers = missing.join(" ");
    if escape_hatch {
        eprintln!(
            "{}",
            super::po::tf(
                "warning: {flags} cannot be enforced: this container's cgroup is missing the controller(s) \
                 `{controllers}`, so the kernel will not see the limit — continuing unenforced because \
                 DELONIX_ALLOW_UNENFORCED_LIMITS is set",
                &[("flags", &flags), ("controllers", &controllers)],
            )
        );
        return Ok(());
    }
    let msg = if rootless {
        super::po::tf(
            "{flags} cannot be enforced: the cgroup this container would run in is missing \
             the controller(s) `{controllers}` — the limit would not exist while this command reports \
             success. `systemd-run --user --scope -p Delegate=yes` does NOT fix this: a scope \
             only receives controllers user@.service itself has, and here it lacks them. Fix, once per host, as root: write `[Service]` and `{delegate}` to \
             {dropin}, run `systemctl daemon-reload`, then `systemctl restart user@<uid>.service` \
             (it ends that user's sessions) or reboot — daemon-reload alone is not enough, and \
             logging out does not restart a lingering user manager. Or set \
             DELONIX_ALLOW_UNENFORCED_LIMITS=1 to run without the limit.",
            &[
                ("flags", &flags),
                ("controllers", &controllers),
                ("delegate", super::system::DELEGATE_LINE),
                ("dropin", super::system::DELEGATE_DROPIN),
            ],
        )
    } else {
        super::po::tf(
            "{flags} cannot be enforced: delonix.slice does not hand down the `{controllers}` \
             controller — the limit would not exist while this command reports success. \
             Check that /sys/fs/cgroup/cgroup.controllers lists them (the kernel may be built \
             without them), or set DELONIX_ALLOW_UNENFORCED_LIMITS=1 to run without the limit.",
            &[("flags", &flags), ("controllers", &controllers)],
        )
    };
    Err(delonix_model::Error::Unavailable(msg))
}

/// Refuses `--device-read/write-bps/iops` when no block device can be resolved
/// for the store this container's rootfs will live in — `io.max` caps ONE named
/// disk, and with none to name the limit does not exist.
///
/// # Why
///
/// [`preflight_controller_limits`] proves the `io` controller is there; that is
/// half of it. The engine used to take the device from `/var/lib/delonix`,
/// `/var/lib` or `/` whatever the store in use, and skip `io.max` without a
/// word when all three were anonymous (major 0: btrfs, overlayfs, tmpfs).
/// Measured 2026-09-27 as root with the store on another disk: `io.max` named
/// the disk of `/var/lib/delonix`, and `dd` under `--device-write-bps 5mb` wrote
/// at 1.9 GB/s, exit 0, no warning. The runtime now resolves the device from
/// the container's own rootfs; this refuses up front when that answer is none.
///
/// `store` is `<root>/containers`, the parent of every container's rootfs.
/// Only probed when a `--device-*` flag was given. Same escape hatch as the
/// other two limit pre-flights.
fn preflight_io_device(opts: &RunOpts, store: &std::path::Path) -> Result<()> {
    if opts.io_max.is_none() {
        return Ok(());
    }
    let escape_hatch = std::env::var_os("DELONIX_ALLOW_UNENFORCED_LIMITS").is_some();
    io_device_decision(store, runtime::io_device_of(store).as_deref(), escape_hatch)
}

/// The decision `preflight_io_device` makes, pure so the refusal is tested
/// without a btrfs mount — including the answer that must not come back: `Ok`
/// with no device.
fn io_device_decision(
    store: &std::path::Path,
    device: Option<&str>,
    escape_hatch: bool,
) -> Result<()> {
    if device.is_some() {
        return Ok(());
    }
    let flags = "--device-read-bps, --device-write-bps, --device-read-iops, --device-write-iops";
    let store = store.display().to_string();
    if escape_hatch {
        eprintln!(
            "{}",
            super::po::tf(
                "warning: {flags} cannot be enforced: no block device could be resolved for the \
                 container store at {store}, so the kernel will not see the limit — continuing \
                 unenforced because DELONIX_ALLOW_UNENFORCED_LIMITS is set",
                &[("flags", flags), ("store", &store)],
            )
        );
        return Ok(());
    }
    Err(delonix_model::Error::Unavailable(super::po::tf(
        "{flags} cannot be enforced: no block device could be resolved for the container store \
         at {store} — io.max caps one named disk, and this filesystem reports none (btrfs, \
         overlayfs and tmpfs do not have one) — so the limit would not exist while this command \
         reports success. Put the store (DELONIX_ROOT) on a filesystem backed by a block device, \
         or set DELONIX_ALLOW_UNENFORCED_LIMITS=1 to run without the limit.",
        &[("flags", flags), ("store", &store)],
    )))
}

#[cfg(test)]
mod io_device_preflight_tests {
    use super::io_device_decision;
    use std::path::Path;

    /// THE regression: `--device-*` with no resolvable device used to run with
    /// no cap and exit 0. Reverting to that makes this `Ok` and fails.
    #[test]
    fn no_device_refuses_with_exit_69() {
        let err = io_device_decision(Path::new("/srv/btrfs/delonix/containers"), None, false)
            .expect_err("no device must refuse, not run uncapped");
        assert_eq!(delonix_model::exitcode::for_error(&err), 69, "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("/srv/btrfs/delonix/containers"), "{msg}");
        assert!(msg.contains("--device-write-bps"), "{msg}");
        assert!(msg.contains("DELONIX_ALLOW_UNENFORCED_LIMITS"), "{msg}");
    }

    #[test]
    fn a_resolved_device_passes() {
        assert!(io_device_decision(
            Path::new("/var/lib/delonix/containers"),
            Some("259:0"),
            false
        )
        .is_ok());
    }

    #[test]
    fn the_escape_hatch_runs_unenforced() {
        assert!(io_device_decision(Path::new("/srv/btrfs/delonix/containers"), None, true).is_ok());
    }
}

/// `container exec`'s stdin, as docker's: the operator's with `-i`, the pty's
/// with `-t`, and `/dev/null` with neither — `echo x | exec <c> cat` prints
/// nothing, where it used to print `x`.
fn exec_stdin_is_null(interactive: bool, tty: bool) -> bool {
    !interactive && !tty
}

#[cfg(test)]
mod exec_stdin_tests {
    #[test]
    fn only_an_exec_with_neither_i_nor_t_reads_dev_null() {
        use super::exec_stdin_is_null as null;
        assert!(null(false, false), "exec <c> cat: /dev/null");
        assert!(!null(true, false), "exec -i: the operator's stdin");
        assert!(!null(false, true), "exec -t: the pty");
        assert!(!null(true, true), "exec -it: the pty");
    }
}

#[cfg(test)]
mod controller_limits_preflight_tests {
    use super::{controller_limits_decision, controllers_wanted, RunOpts};

    fn have(list: &str) -> Vec<String> {
        list.split_whitespace().map(str::to_string).collect()
    }

    /// THE regression: the host measured on 2026-09-27 (`cpu memory pids`)
    /// with `--device-write-bps`. Before this, a warning and exit 0 while the
    /// disk took 1.6 GB/s. Reverting to the warning makes this `Ok` and fails.
    #[test]
    fn io_requested_without_the_controller_refuses_with_exit_69() {
        let err =
            controller_limits_decision(&["io"], &have("cpu memory pids"), true, false).unwrap_err();
        assert_eq!(
            crate::cmd::exitcode::for_error(&err),
            crate::cmd::exitcode::UNAVAILABLE
        );
        let msg = err.to_string();
        assert!(msg.contains("--device-write-bps"), "{msg}");
        assert!(msg.contains("--io-weight"), "{msg}");
    }

    #[test]
    fn cpuset_requested_without_the_controller_refuses() {
        let err = controller_limits_decision(&["cpuset"], &have("cpu memory pids"), true, false)
            .unwrap_err();
        assert!(err.to_string().contains("--cpuset"), "{err}");
    }

    /// The error must name the remedy that works — the drop-in with the full
    /// controller list — and say that the scope does not, because the scope is
    /// what the old warning sent people to and it was measured not to work.
    #[test]
    fn rootless_message_names_the_drop_in_and_rules_out_the_scope() {
        let msg = controller_limits_decision(&["io"], &[], true, false)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("Delegate=cpu cpuset io memory pids"), "{msg}");
        assert!(
            msg.contains("/etc/systemd/system/user@.service.d/"),
            "{msg}"
        );
        assert!(msg.contains("does NOT fix"), "{msg}");
        assert!(msg.contains("DELONIX_ALLOW_UNENFORCED_LIMITS"), "{msg}");
    }

    #[test]
    fn with_the_controller_it_proceeds() {
        assert!(controller_limits_decision(
            &["io", "cpuset"],
            &have("cpuset cpu io memory pids"),
            true,
            false
        )
        .is_ok());
    }

    #[test]
    fn the_escape_hatch_lets_it_run() {
        assert!(controller_limits_decision(&["io"], &have("cpu memory pids"), true, true).is_ok());
    }

    /// Only the controller that is really missing is named: a host with `io`
    /// and no `cpuset` must not be told its I/O flags are refused.
    #[test]
    fn names_only_the_missing_controller() {
        let msg = controller_limits_decision(&["io", "cpuset"], &have("io"), true, false)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("--cpuset"), "{msg}");
        assert!(!msg.contains("--device-write-bps"), "{msg}");
    }

    #[test]
    fn only_requested_flags_become_controllers() {
        assert!(controllers_wanted(&RunOpts::default()).is_empty());
        let io = RunOpts {
            io_max: Some("wbps=5242880".into()),
            ..RunOpts::default()
        };
        assert_eq!(controllers_wanted(&io), vec!["io"]);
        let both = RunOpts {
            cpuset: Some("0".into()),
            io_weight: Some("200".into()),
            ..RunOpts::default()
        };
        assert_eq!(controllers_wanted(&both), vec!["cpuset", "io"]);
    }
}

#[cfg(test)]
mod resource_limits_preflight_tests {
    use super::resource_limits_decision;

    #[test]
    fn nothing_requested_never_refuses_whatever_the_delegation() {
        assert!(resource_limits_decision(false, false, false).is_ok());
        assert!(resource_limits_decision(false, true, false).is_ok());
    }

    #[test]
    fn requested_and_delegated_proceeds_with_no_warning() {
        assert!(resource_limits_decision(true, true, false).is_ok());
    }

    #[test]
    fn requested_without_delegation_and_without_escape_hatch_refuses() {
        let err = resource_limits_decision(true, false, false).unwrap_err();
        assert_eq!(
            crate::cmd::exitcode::for_error(&err),
            crate::cmd::exitcode::UNAVAILABLE
        );
    }

    #[test]
    fn requested_without_delegation_with_escape_hatch_proceeds() {
        assert!(resource_limits_decision(true, false, true).is_ok());
    }
}

/// The mounts `--volumes-from` copies, as the `-v` specs admission reads: a
/// mount whose source is a named volume's data directory under `root` is that
/// volume's name (not a host bind); anything else is the host path it is.
/// PURE.
fn volumes_from_specs(mounts: &[delonix_compute::Mount], root: &std::path::Path) -> Vec<String> {
    let volumes = root.join("volumes");
    mounts
        .iter()
        .map(|m| {
            let src = std::path::Path::new(&m.source);
            match src.strip_prefix(&volumes).ok().and_then(|r| {
                let mut parts = r.components();
                let name = parts.next()?.as_os_str().to_str()?.to_string();
                (parts.next()?.as_os_str() == "_data").then_some(name)
            }) {
                Some(name) => format!("{name}:{}", m.target),
                None => format!("{}:{}", m.source, m.target),
            }
        })
        .collect()
}

/// Runs `f` with the host as the `container run` use case's `WorkloadRuntime`
/// (`delonix_linux::workload::HostWorkload`), composed with what this CLI owns:
/// the network's answers, the health monitor, the printed id and the removal of
/// what a refused start left behind.
pub(crate) fn with_host_workload<R>(
    images: &ImageStore,
    store: &Store,
    f: impl FnOnce(&runtime::workload::HostWorkload<'_>) -> R,
) -> R {
    with_host_workload_publishing(images, store, &|| {}, &|| {}, f)
}

/// [`with_host_workload`] for a caller that has something to let go once the
/// record exists (`HostWorkload::on_published`, an unsupervised start), or
/// something to do after a supervised one (`on_started`).
fn with_host_workload_publishing<R>(
    images: &ImageStore,
    store: &Store,
    on_published: &dyn Fn(),
    on_started: &dyn Fn(),
    f: impl FnOnce(&runtime::workload::HostWorkload<'_>) -> R,
) -> R {
    let addresses = |l: &delonix_compute::launch::Launch| {
        let a = delonix_sdn::run_network::launch_addresses(l);
        (a.dns, a.hosts_ip)
    };
    // A container with its OWN uplink (this slirp, or the rootful veth below) never
    // crosses the holder's private-egress guard, so the node's guard is installed in
    // its netns first — before the uplink exists and before the workload runs. The
    // slirp's own network stays open (its resolver and gateway live there).
    let attach_slirp = |pid: i32, ports: &[String]| -> delonix_linux::Result<()> {
        delonix_sdn::infra::apply_container_egress_guard(
            pid,
            &[delonix_sdn::infra::INFRA_TAP_SUBNET],
            &[],
        )
        .and_then(|()| delonix_sdn::slirp_attach(pid, ports))
        .map_err(|e| delonix_linux::Error::Engine(delonix_model::Error::from(e)))
    };
    // The rootful twin of `attach_slirp`: wires veth+bridge+NAT for the default
    // `--net private` uplink when the engine runs with privilege (slirp is
    // rootless-only). The launch flag picks which of the two runs. It hands the
    // container the host's resolvers, so the guard keeps port 53 to the private ones.
    let attach_uplink = |pid: i32, ip: &str| -> delonix_linux::Result<()> {
        let resolvers = delonix_sdn::infra::private_resolvers(
            &std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default(),
        );
        delonix_sdn::infra::apply_container_egress_guard(pid, &[], &resolvers)
            .and_then(|()| delonix_sdn::uplink::rootful_uplink_attach(pid, ip))
            .map_err(|e| delonix_linux::Error::Engine(delonix_model::Error::from(e)))
    };
    let detach_slirp = |c: &Container, pid: i32| {
        delonix_sdn::run_network::reap_own_slirp(c, pid);
        // The host-side veth dies with the netns; this only returns the lease.
        delonix_sdn::uplink::reap_own_uplink(c);
    };
    let on_first_start = |c: &Container| {
        on_started();
        if let Some(cfg) = c.health.clone() {
            spawn_health_monitor(c.id.clone(), cfg);
        }
    };
    let on_supervised = |c: &Container| println!("{}", c.id);
    let discard = |id: &str| discard_unstarted(images, store, id);
    // A supervised `--rm`, after the last exit; a failure leaves the record behind.
    let remove = |c: &Container, pid: Option<i32>| {
        let _ = destroy_container(images, store, c, pid, true);
    };
    let pod_infra = |c: &Container| super::pod::await_infra(store, c);
    let state_root = super::util::state_root();
    f(&runtime::workload::HostWorkload {
        store,
        state_root: &state_root,
        addresses: &addresses,
        attach_slirp: &attach_slirp,
        attach_uplink: &attach_uplink,
        detach_slirp: &detach_slirp,
        on_first_start: &on_first_start,
        on_published,
        silent_death: super::po::t(
            "the container did not start, and the supervisor died before saying why",
        ),
        on_supervised: &on_supervised,
        discard: &discard,
        remove: &remove,
        pod_infra: &pod_infra,
    })
}

/// Reserves a FREE ephemeral host port for `--publish-all`, by the same trick
/// `can_bind_host_port` uses: bind `:0` on loopback, let the kernel choose, read
/// the assigned port, and drop the socket so the publish can claim it. The
/// window between here and the slirp's own bind is the same tiny race every
/// `-p` already runs (the port-conflict check below re-probes), and the chosen
/// port is high (32768+), so it never hits the sub-1024 privilege wall.
fn ephemeral_host_port(proto: delonix_sdn::Proto) -> Option<u16> {
    use std::net::{TcpListener, UdpSocket};
    match proto {
        delonix_sdn::Proto::Tcp => TcpListener::bind("127.0.0.1:0")
            .ok()
            .and_then(|l| l.local_addr().ok())
            .map(|a| a.port()),
        delonix_sdn::Proto::Udp => UdpSocket::bind("127.0.0.1:0")
            .ok()
            .and_then(|s| s.local_addr().ok())
            .map(|a| a.port()),
    }
}

pub(crate) fn cmd_run(images: &ImageStore, store: &Store, mut opts: RunOpts) -> Result<()> {
    // Pre_spawn phase profiler (ADR-0095) — a strict no-op unless
    // `DELONIX_PROFILE_SPAWN` is set; measures the parent's work upstream of
    // `spawn` so the warm plane can be aimed. See `super::prespawn`.
    super::prespawn::begin();
    // Imperative pod join (Podman `run --pod <name>`): a CLI caller sets `pod`
    // but never the hidden `pod_infra_pid`. Resolve it from the pod's existing
    // first member, so the SECOND and later `run --pod` into the SAME pod join
    // its IPC/UTS/hostname instead of each starting its own set. `create_pod`
    // sets the pid explicitly for its own members, so this only fills the gap
    // the imperative path leaves: None + no members yet → this member becomes
    // the holder; None + a member exists → it finds and joins it.
    if opts.pod_infra_pid.is_none() {
        if let Some(netns) = opts.pod.clone() {
            // `opts.pod` is the pod's NETNS name (`pod-<name>`, normalized in
            // `run_opts_from_args`); the membership lookup wants the pod NAME.
            // Derive it back off the known prefix.
            let pod_name = netns.strip_prefix("pod-").unwrap_or(&netns);
            opts.pod_infra_pid = super::pod::infra_pid_of(store, pod_name);
        }
    }
    // The node's runtime policy, BEFORE anything is created or pulled. Same
    // placement reason as the capability ceiling in the CRI: everything reaching
    // here was already authorised by whoever called it, and a policy that lives
    // only in a cluster's admission chain runs on another machine this node
    // cannot verify.
    //
    // Ahead of the image resolution on purpose: a policy that bans a registry
    // stops the request before a single byte is fetched from it.
    //
    // No policy file = no ceiling, byte for byte the old behaviour. A file that
    // exists and does not parse is an ERROR: somebody's intent is unknown, and
    // running anyway is the silent degradation this engine refuses elsewhere.
    //
    // The hardening the request asks to relax goes in too, read from the same
    // fields the run will honour: a policy that judged `--privileged` alone
    // admitted the same container as `--cap-add ALL -v /:/host`.
    let security = delonix_compute::run::parse_security_opts(&opts.security_opt)?;
    // Unconfined IN EFFECT: an allow-all seccomp file or an AppArmor profile
    // loaded in unconfined mode is the word `unconfined` by another name.
    let (seccomp_unconfined, apparmor_unconfined) =
        delonix_compute::run::effectively_unconfined(&security, opts.apparmor.as_deref(), |p| {
            std::fs::read_to_string(p).ok()
        });
    // What every container already gets: re-asking for it (the CRI's
    // capability ceiling always does) is not a request for more.
    let engine_default_caps: Vec<&'static str> = delonix_linux::capabilities::KEPT_CAPS
        .iter()
        .filter_map(|&n| delonix_linux::capabilities::cap_name(n))
        .collect();
    super::policy::enforce(
        &super::util::state_root(),
        opts.name.as_deref().unwrap_or(&opts.image),
        &super::policy::Request::container(
            named_image(&opts.image),
            opts.privileged,
            opts.net.is_empty() || opts.net == "host",
        )
        .with_hardening(super::policy::ContainerHardening {
            cap_add: &opts.cap_add,
            default_caps: &engine_default_caps,
            host_pid: opts.host_pid,
            host_ipc: opts.host_ipc,
            seccomp_unconfined,
            apparmor_unconfined,
            volumes: &opts.volumes,
            devices: &opts.devices,
            gpus: opts.gpus.as_deref(),
            masked_paths: &opts.masked_path,
            readonly_paths: &opts.readonly_path,
        }),
    )?;
    // The anti-spoofing GRANTS (`--allow-source`, `--no-source-check`): unlike
    // the ceiling above, absent from the policy means NOT granted.
    super::policy::authorise_source_overrides(
        &super::util::state_root(),
        opts.name.as_deref().unwrap_or(&opts.image),
        &opts.allow_source,
        opts.no_source_check,
    )?;
    // The private-egress guard is the one rule of the policy enforced on the
    // packet path rather than here: hand it to the network holder before this
    // workload can be attached, so a `policy.json` edited by hand is in force
    // for it. A no-op when nothing changed or the node never asked for one.
    super::policy::sync_private_egress(&super::util::state_root())?;
    // Same reasoning, same place as the policy check above: refuse before
    // anything is created, not after. See `preflight_resource_limits`.
    preflight_resource_limits(&opts)?;
    preflight_controller_limits(&opts)?;
    preflight_io_device(&opts, &images.root().join("containers"))?;
    // The combinations of flags that cannot mean anything, refused before any
    // side effect — see `delonix_compute::preflight` for the two that used to be
    // checked only after the workload had run, or never.
    delonix_compute::preflight::check_run_opts(&opts)?;
    refuse_unusable_options(&opts)?;
    // Not for a pod: there the kubelet's limit is the author's, and Kubernetes
    // accepts one this small.
    if let (Some(m), None) = (&opts.memory, &opts.kube_cgroup_parent) {
        runtime::check_memory_floor(m)?;
    }
    super::prespawn::mark("policy_preflight");
    // `--publish-all`/`-P`: read the image's EXPOSEd ports and fold one publish
    // entry per port into `opts.ports`, so the rest of the function (ownership,
    // slirp attach, the stored `ports`, the re-exec spec) handles them exactly
    // like a `-p`. Mirrors how `--volumes-from` resolves against the store.
    //
    // Only the first pass resolves: the re-exec receives the concrete specs in
    // the spec file it reads, so resolving again there would double them. Each
    // exposed port gets a free EPHEMERAL host port (Docker's `-P` behaviour),
    // left loopback-by-default via `normalize_publish_spec` downstream — a bare
    // `<port>:<cont>` with no address, exactly like a bare `-p`.
    if opts.publish_all && std::env::var("DELONIX_REEXEC_ID").is_err() {
        if let Ok(img) = images.resolve(&opts.image) {
            for ep in &img.config.exposed_ports {
                let (cont, proto) = match ep.split_once('/') {
                    Some((p, pr)) => (p, pr.to_ascii_lowercase()),
                    None => (ep.as_str(), "tcp".to_string()),
                };
                let transport = match delonix_sdn::Proto::parse(&proto) {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                let Some(hp) = ephemeral_host_port(transport) else {
                    return Err(Error::Invalid(format!(
                        "--publish-all: could not reserve a host port for exposed {ep}"
                    )));
                };
                opts.ports.push(format!("{hp}:{cont}/{proto}"));
            }
        }
    }
    // Intact copy for the re-exec (the destructuring below consumes opts).
    let opts_copy = opts.clone();
    let RunOpts {
        detach,
        name,
        net,
        namespace,
        ports,
        rm,
        image,
        quiet,
        wait_healthy,
        wait_timeout,
        pod,
        pod_infra_pid,
        pod_shared_pid,
        pod_pidns_pid,
        cidfile,
        ..
    } = opts;
    // Docker `--cidfile`: refuse up front if the target already exists (never
    // clobber), so the operator learns before anything is created.
    if let Some(path) = &cidfile {
        if std::path::Path::new(path).exists() {
            return Err(Error::Invalid(format!(
                "--cidfile '{path}' already exists — remove it or choose another path"
            )));
        }
    }
    // Isolation namespace (default `default`). It goes into an nft set name (via
    // `dlxns_set`, which HASHES it → safe) and into a control-line token (which
    // `attach_container` sanitizes). Here we only ensure it's non-empty.
    let namespace = namespace
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "default".into());
    // Port RANGES (`-p 8000-8002:9000-9002`, Docker syntax) expand into one spec per
    // port here, at the boundary — everything downstream (ownership, unpublish, the
    // stored `ports`) is keyed on a single port and stays that way.
    let ports: Vec<String> = ports
        .iter()
        .map(|s| delonix_sdn::expand_publish_range(s).map_err(delonix_model::Error::from))
        .collect::<Result<Vec<_>>>()?
        .concat();
    // And the bind address becomes EXPLICIT here, in the same boundary pass, so the
    // record keeps what was actually bound instead of a spec whose address gets
    // re-resolved from the environment on every `start`. See
    // `delonix_sdn::normalize_publish_spec` for the two measured directions of that
    // bug; everything downstream (the preflight below, the slirp attach, the stored
    // `ports`, the re-exec's spec file) reads the normalized form from here on.
    let ports: Vec<String> = ports
        .iter()
        .map(|s| delonix_sdn::normalize_publish_spec(s).map_err(delonix_model::Error::from))
        .collect::<Result<Vec<_>>>()?;
    // Validate the `-p`s BEFORE creating anything (clear error, no leftovers).
    for spec in &ports {
        let (addr, hp, cp, proto) = delonix_sdn::parse_publish_addr(spec)?;
        // A host port below 1024 is bound by the slirp as THIS unprivileged user, so
        // it fails with the slirp's opaque `add_hostfwd` JSON — after the container is
        // already up. Same treatment as the port-conflict error below: state the fact,
        // then the ways out as ready-to-copy commands.
        let bind = delonix_sdn::publish_bind_addr(addr.as_deref());
        // The probe speaks the transport being published: `tcp/5070` and `udp/5070`
        // are independent bindings, and this used to ask about TCP whatever the spec
        // said — blind for every UDP publish.
        let transport = delonix_sdn::Proto::parse(&proto)?;
        match hp.parse::<u16>() {
            Ok(p) if !delonix_sdn::can_bind_host_port(&bind, p, transport) => {
                return Err(Error::Invalid(super::po::tf(
                    "host port {hp} needs privilege to bind — rootless cannot publish \
                     ports below net.ipv4.ip_unprivileged_port_start\n\
                     \n\
                     fix it with ONE of these:\n\
                     \x20 delonix container run -p {alt}:{cp} ...    # publish on an unprivileged port\n\
                     \x20 curl -fsSL {url} | bash -s -- --low-ports    # or lower the threshold for good (host-wide)",
                    &[
                        ("hp", hp.as_str()),
                        // 80 → 8080, 443 → 8443, 22 → 8022; always inside u16.
                        ("alt", &(p as u32 + 8000).to_string()),
                        ("cp", cp.as_str()),
                        // The installer's `--low-ports` writes the sysctl to
                        // /etc/sysctl.d, so it survives a reboot — a bare
                        // `sysctl -w` here would send the user down a path that
                        // silently reverts on the next boot.
                        (
                            "url",
                            "https://github.com/ngolacloud/delonix/\
                             releases/latest/download/install.sh",
                        ),
                    ],
                )));
            }
            _ => {}
        }
    }
    if net == "none" && !ports.is_empty() {
        return Err(Error::Invalid(
            "-p/--publish is not compatible with --net none (netns has no connectivity)".into(),
        ));
    }
    // Port taken: fail HERE, with an error that says who holds it and what to do.
    // Without this, the collision only blew up deep down in the slirp and dumped
    // raw JSON (`add_hostfwd: slirp_add_hostfwd failed`) — the user was left not
    // knowing it was a port conflict, nor with whom.
    // On the 2nd re-exec pass the port was already checked (and the container
    // itself isn't in the store yet) — checking here would give a false conflict.
    if std::env::var("DELONIX_REEXEC_ID").is_err() {
        for spec in &ports {
            let (addr, hp, cp, proto) = delonix_sdn::parse_publish_addr(spec)?;
            if let Some(owner) = port_owner(store, &hp)? {
                // Structured like the `cluster apply` recipes: the fact first,
                // then the possible ways out as ready-to-copy commands — whoever
                // hits this error resolves it without going to --help.
                let alt = hp.parse::<u32>().map(|n| n + 10000).unwrap_or(18080);
                return Err(Error::Conflict(super::po::tf(
                    "port {hp} is already published by container '{owner}'\n\
                     \n\
                     fix it with ONE of these:\n\
                     \x20 delonix container stop {owner}    # stops whoever holds port {hp}\n\
                     \x20 delonix container run -p {alt}:{cp} ...    # or publish on another port\n\
                     \x20 delonix container update {owner} --publish-rm {hp}    # or hot-unpublish it",
                    &[
                        ("hp", hp.as_str()),
                        ("owner", owner.as_str()),
                        ("alt", &alt.to_string()),
                        ("cp", cp.as_str()),
                    ],
                )));
            }
            // A VM holds its published ports for as long as its record
            // exists, stopped or not (ADR-0130 D3): the same refusal, by name.
            if let Some(owner) =
                super::vm_publish::vm_holding(&super::util::state_root(), &hp, None)?
            {
                let alt = hp.parse::<u32>().map(|n| n + 10000).unwrap_or(18080);
                return Err(Error::Conflict(super::po::tf(
                    "port {hp} is already published by VM '{owner}', which keeps it until it is destroyed\n\
                     \n\
                     fix it with ONE of these:\n\
                     \x20 delonix vm destroy {owner}    # releases port {hp}\n\
                     \x20 {retry}    # or publish on another port",
                    &[
                        ("hp", hp.as_str()),
                        ("owner", owner.as_str()),
                        ("retry", &format!("delonix container run -p {alt}:{cp} ...")),
                    ],
                )));
            }
            // `port_owner` only knows about OUR containers — a host process this
            // engine never heard of (another user's server, a stray listener) is
            // invisible to it and, on top of that, sails through the privilege
            // probe above too (`can_bind_host_port` deliberately answers `true`
            // for `EADDRINUSE` — see its doc comment — precisely so as not to
            // steal THIS diagnosis). Without this check the conflict only
            // surfaced deep inside the slirp handshake, minutes later once the
            // image had already been pulled and a container already created for
            // it — measured: `delonix container run -d -p 8080:8080 <image>`
            // against a host process already on :8080 took 15s+ to fail, with the
            // raw `add_hostfwd failed` JSON as the only clue.
            if let Some(e) = host_port_conflict_error(&hp, &cp, addr.as_deref(), &proto) {
                return Err(e);
            }
        }
    }
    let id = std::env::var("DELONIX_REEXEC_ID").unwrap_or_else(|_| generate_id());
    let reexec = std::env::var("DELONIX_REEXEC_ID").is_ok();
    // Docker `--cidfile`: write the full id now that it exists. Only on the
    // first pass (not the `--pod`/custom-net re-exec, which shares the same id
    // and would just rewrite the same file). Existence was already refused above.
    if let (Some(path), false) = (&cidfile, reexec) {
        std::fs::write(path, &id)
            .map_err(|e| Error::Invalid(format!("--cidfile '{path}': {e}")))?;
    }

    // The name, and its uniqueness in the namespace, need the store and a
    // translated refusal; everything after that goes through the Compute use case.
    let cname = match name {
        Some(n) => n,
        None => {
            let existing: Vec<String> = store.list()?.iter().map(|c| c.name.clone()).collect();
            super::names::derived_name(&id, |n| existing.iter().any(|e| e == n))
                .unwrap_or_else(|| format!("dlx-{}", &id[..8.min(id.len())]))
        }
    };
    // BUG FIXED HERE (HIGH, found live by adversarial review): no code path
    // anywhere ever validated a container's name — unlike VM/Secret/Volume,
    // which all got a `valid_*_name` boundary check in earlier audits. The
    // internal DNS resolver (`delonix-sdn::infra::parse_internal_name`)
    // treats any name WITHOUT a `.delonix.internal`/`.delonix.io` suffix as a
    // whole-name match resolvable from ANY namespace — an ordinary
    // `container run --name registry.npmjs.org` (no manifest, no privilege)
    // makes the holder's node-wide DNS server answer every OTHER container's
    // lookup of that hostname with the attacker's own IP, hijacking it across
    // every namespace, silently, ahead of the real upstream forward.
    if let Some(why) = name_refusal(&cname) {
        return Err(Error::Invalid(why));
    }
    // UNIQUE name WITHIN THE NAMESPACE, like k8s. Without uniqueness at all,
    // several containers with the same name got created: `find` resolves to the
    // first, and an `rm <name>` only caught that one — the rest were left
    // orphaned and invisible to management by name (seen the hard way: 2x
    // `loja-app` + 2x `loja-db`).
    //
    // It used to be unique GLOBALLY, which made a namespace something that was
    // not a name space: `--name web -n teamA` refused `web` in `teamB`, so two
    // teams could not both own `db`/`web`/`api` — exactly the names everyone
    // uses — and had to hand-prefix what the namespace already said (ADR-0011
    // §3). The pair is the boundary the rest of the model already draws.
    // Hold an exclusive claim on the (namespace, name) pair across the
    // uniqueness check AND the save below. The store is keyed by id, so without
    // it two `run --name X` racing both pass this check and both persist a
    // record sharing the name — proved live: 2x `loja-app`, 2x `loja-db`, and
    // again here. Keyed the same way the node-api create path keys it, so a CLI
    // create and a gRPC create of the same pair serialise too. Released when
    // cmd_run returns.
    //
    // ONLY on the first pass. The custom-network path re-execs a SECOND
    // `cmd_run` (reexec) that this one WAITS on while still holding the claim —
    // so the child re-acquiring the same name lock would deadlock on its parent
    // (seen as a 30s lock timeout on the custom-net attach). The first pass has
    // already claimed the name and written the record; the re-exec must neither
    // re-claim nor re-run the uniqueness check (which would now find the record
    // the first pass just wrote and falsely report a self-conflict).
    //
    // It is let go as soon as the record exists, by whichever pass publishes it: the
    // re-exec inherits it. Held until `cmd_run` returned, a FOREGROUND run kept it
    // for the container's whole life, and an unrelated name that hashed to the same
    // lock failed after 30 s (#1754).
    let name_claim = if reexec {
        inherited_name_claim()
    } else {
        let claim = store.claim_name(&format!("{namespace}.{cname}"))?;
        if let Some(dup) = store
            .list()?
            .iter()
            .find(|c| c.name == cname && c.namespace == namespace)
        {
            return Err(Error::Conflict(super::po::tf(
                "the name '{name}' is already in use in namespace '{ns}' by container {id} — pick another or remove it first",
                &[
                    ("name", cname.as_str()),
                    ("ns", namespace.as_str()),
                    ("id", dup.short_id()),
                ],
            )));
        }
        Some(claim)
    };
    // ---- what the record needs from files, the image and this node ----
    // `--env-file`: read here, parsed by the builder (each file before `-e`).
    // Volumes, devices, image, rootfs, `--env-file`, `--user` — resolved through the
    // read ports (`delonix_compute::ports`), then the record is built from them.
    let apparmor_disabled = |profile: &str| {
        delonix_linux::Error::ApparmorUnavailable(super::po::tf(
            "--apparmor {p}: AppArmor is not enabled on this host, so nothing would confine this \
             container",
            &[("p", profile)],
        ))
    };
    let (allow_source, no_source_check) =
        (opts_copy.allow_source.clone(), opts_copy.no_source_check);
    let override_name = cname.clone();
    let on_attached = |namespace: &str| {
        // A named namespace on a host that does not filter bridge traffic is
        // refused (DX-6305) before anything else is applied to the port.
        refuse_if_namespace_isolation_inert(namespace)?;
        // The attach pinned the port to the container's own address; the grants
        // the policy authorised in the preflight are applied on top. A failure
        // leaves the port pinned (fail-closed) and says so.
        if let Err(e) = apply_source_overrides(&id, &override_name, &allow_source, no_source_check)
        {
            super::output::error(&e.to_string());
        }
        Ok(())
    };
    let register_expose = |name: &str, namespace: &str, ip: &str, port: u16| {
        super::ingress_proxy::auto_register(name, namespace, ip, port)
    };
    let unpacking = |prepare: &mut dyn FnMut() -> Result<std::path::PathBuf>| {
        let mut prog = super::output::Progress::new();
        prog.step_after(
            super::po::t("unpacking the image"),
            "📦",
            std::time::Duration::from_millis(800),
        );
        let path = prepare()?;
        prog.ok();
        Ok(path)
    };
    let host_network = delonix_sdn::run_network::HostNetwork {
        state_root: super::util::state_root(),
        on_attached: &on_attached,
        register_expose: &register_expose,
    };
    // Resolving prepares the rootfs, and every refusal from here to the launch (an
    // unknown `--user`, a bad `--security-opt`, a network that will not attach)
    // used to leave that directory behind with no record to find it by. The guard
    // discards it on any early return; `launch::start` owns the cleanup after that.
    let mut unstarted = UnstartedGuard {
        images,
        store,
        id: &id,
        armed: true,
    };
    // The `docker pull`-style per-layer block for a `run`/`create` whose
    // image is not local yet — the same renderer `image pull` draws with.
    // BUG FOUND live: this path printed «pulling nginx…» and then went mute
    // for the whole download.
    super::prespawn::mark("claims");
    let pull_renderer = super::output::PullRenderer::new();
    let on_pull_event = |ev: delonix_oci::registry::PullEvent<'_>| pull_renderer.handle(ev);
    let resolved = delonix_compute::run::resolve_run(
        &opts_copy,
        id.clone(),
        cname,
        namespace.clone(),
        reexec,
        &delonix_oci::run_images::HostImages {
            store: images,
            announce_pull: &super::util::announce_pull,
            pull_events: Some(&on_pull_event),
            admit: &|reference, digest, img| {
                super::scan::admit_pulled(images, reference, digest, img)
            },
            unpacking: &unpacking,
            user_error: &user_lookup_error,
        },
        &delonix_volume::HostVolumes {
            root: super::util::state_root(),
            own_only: delonix_volume::own_namespace_only(),
        },
        &delonix_linux::cdi::HostDevices,
        &delonix_linux::run_host::HostRuntime {
            state_root: super::util::state_root(),
            apparmor_disabled: &apparmor_disabled,
        },
    )?;
    // No `pull_renderer.finish()` here, deliberately: every layer's final
    // `Done` event already forces a redraw, and `resolve_run` printed the
    // unpacking line BELOW the block by the time this returns — a cursor-up
    // redraw now would overwrite it (seen live: the block stamped over the
    // «unpacking the image» line).
    super::prespawn::mark("resolve_rootfs");
    print_notices(&resolved.notices);
    let rootfs = resolved.rootfs;
    let mut mounts = resolved.mounts;
    let apparmor_profile = resolved.apparmor_profile;
    let mut c = delonix_compute::run::build_record(&opts_copy, resolved.record)?;
    c.image_id = images.resolve(&c.image).ok().map(|i| i.id);
    if !c.secret_files {
        warn_file_only_keys(&c.secrets);
    }
    // Docker/Podman `--volumes-from`: copy every mount of each named container
    // into this one. The source's mounts are already RESOLVED (host paths,
    // volume roots), so they transplant directly — no re-resolution. `:ro`
    // forces every copied mount read-only; `:rw` (or no suffix) keeps the
    // source's own mode. Goes into BOTH the launch set (`mounts`) and the record
    // (`c.mounts`) so it survives a `start`. A missing source is a clear error.
    for spec in &opts_copy.volumes_from {
        let (src, force_ro) = match spec.rsplit_once(':') {
            Some((n, "ro")) => (n, true),
            Some((n, "rw")) => (n, false),
            _ => (spec.as_str(), false),
        };
        let source = find(store, src)?;
        // Admission judged `opts.volumes` and nothing else, so the host binds
        // this copies were never asked about: `--volumes-from` a static pod
        // took `/etc/kubernetes/pki` past `workloadSecurity: baseline`. The
        // copied set is judged as `-v` specs before anything is added.
        let as_specs = volumes_from_specs(&source.mounts, &super::util::state_root());
        super::policy::enforce(
            &super::util::state_root(),
            opts_copy.name.as_deref().unwrap_or(&opts_copy.image),
            &super::policy::Request::container(named_image(&opts_copy.image), false, false)
                .with_hardening(super::policy::ContainerHardening {
                    volumes: &as_specs,
                    ..Default::default()
                }),
        )?;
        for m in &source.mounts {
            let mut m = m.clone();
            if force_ro {
                m.readonly = true;
            }
            mounts.push(m.clone());
            c.mounts.push(m);
        }
    }
    // A container some policy document governs is born CLOSED (ADR-0069): the
    // chain exists before the process does, and the record carries the same state
    // so a restart cannot reopen it. `stack apply` releases it after the policy
    // layers; a failed apply leaves it closed.
    if opts_copy.policy_hold {
        c.firewall = Some(policy_hold_firewall(&c.namespace));
        c.annotations
            .insert(POLICY_HOLD_ANNOTATION.to_string(), "1".to_string());
    }

    // A restart policy that asks to be kept up is SILENTLY ineffective across a
    // host reboot while boot persistence is off: this engine is daemonless, so
    // nothing re-creates the container on boot unless `system boot enable`
    // installed its systemd unit. Docker hides this because its daemon is always
    // enabled; here it is a footgun the engine refuses to leave silent. Warn
    // once, on the user's own invocation (never the re-exec child), and never
    // block — it is a heads-up, not a failure.
    if !reexec
        && super::boot::wants_to_be_up(Some(opts_copy.restart.as_str()))
        && !super::boot::unit_installed_for(&c.namespace, &c.name)
    {
        eprintln!(
            "warning: restart policy '{}' will NOT survive a host reboot until \
             `delonix system boot enable` is run — this engine is daemonless, so nothing \
             brings the container back on its own.",
            opts_copy.restart
        );
    }

    // `create` (the engine's `docker create`): persist the record in its born
    // `Created` state — `build_record` already set it, and `reconcile_status`
    // leaves `Created` alone — and stop here, BEFORE any network attach or
    // launch. The rootfs `resolve_run` prepared stays on disk (disarm the guard
    // that would otherwise discard it), for the `container start` that launches
    // it later from this very record, exactly as `start` does a stopped one. The
    // desired network/ports/expose are recorded so that `start` reproduces them.
    if opts_copy.no_start {
        c.ports = ports.clone();
        c.network = custom_net_name(&net);
        c.expose = opts_copy.expose;
        // What `launch::start` puts on the record of a `run`. It is not reached
        // from here, so `create --restart always` recorded no policy and the
        // container was never restarted; the health check was lost the same way.
        c.health = opts_copy.health.clone();
        c.no_healthcheck = opts_copy.no_healthcheck;
        if delonix_compute::launch::policy_supervised(&opts_copy.restart) {
            c.restart_policy = Some(opts_copy.restart.clone());
        }
        store.save(&c)?;
        unstarted.armed = false;
        delonix_node::events::emit(
            &super::util::state_root(),
            "container",
            "create",
            &c.id,
            &c.name,
            Some(&image),
        );
        if !quiet {
            println!("{id}");
        }
        return Ok(());
    }

    let custom_net = custom_net_name(&net);
    let mut attached_ip = None;
    // `--net container:<name>` (Docker/Podman parity): the new container joins an
    // already-running container's NETWORK namespace — same IP, same published
    // ports. It reuses the pod member's seam exactly — the re-exec enters the
    // target's netns (`nsenter … ip netns exec`) and the 2nd pass runs there
    // without creating a netns of its own. Only the NET namespace is shared, not
    // IPC/UTS/PID (`pod_infra_pid` stays `None`) — the same subset Docker shares.
    if let Some(target_name) = delonix_compute::preflight::net_container_target(&net) {
        if reexec {
            // 2nd pass: already inside the target's netns. Record the shared
            // address (for `/etc/hosts` and the record), then fall through to the
            // launch — `custom_net` is `None`, so nothing network-of-our-own runs,
            // and `second_pass` keeps us from creating a netns of our own.
            attached_ip = std::env::var("DELONIX_REEXEC_IP")
                .ok()
                .filter(|s| !s.is_empty());
            c.ip = attached_ip.clone();
        } else {
            let target = find_net_join_target(store, target_name, &namespace)?;
            match net_join_netns(&target)? {
                NetJoin::Named { netns, ip } => {
                    // The target OWNS the netns, so `detach_on_fail = false`: a
                    // failed start of ours must never tear down its network — the
                    // same contract a pod member's re-exec states.
                    return reexec_into_netns(
                        &id,
                        &netns,
                        &ip,
                        &opts_copy,
                        false,
                        name_claim.as_ref(),
                    );
                }
                NetJoin::Host => {
                    // The target runs in the host (session) netns; so does this
                    // container — directly here, no re-exec and no netns of its
                    // own (the fall-through launch has `net_none = false` and no
                    // slirp ports, so it inherits the session's netns as the
                    // target did).
                }
            }
        }
    }
    if let Some(n) = &custom_net {
        if reexec {
            attached_ip = std::env::var("DELONIX_REEXEC_IP").ok();
        } else {
            let mut notices = Vec::new();
            let attached = delonix_compute::network::attach_custom_network(
                &opts_copy,
                &c,
                n,
                &host_network,
                &mut notices,
            );
            print_notices(&notices);
            let (netns, ip) = attached?;
            if let Some(fw) = c.firewall.as_ref().filter(|_| opts_copy.policy_hold) {
                // Before the re-exec starts the process: no packet of this
                // container ever meets an open chain. If the chain cannot be
                // installed the container is not started (fail closed).
                if let Err(e) = infra::apply_firewall_all(&c.id, &[ip.as_str()], fw) {
                    infra::detach_container(&c.id, &ip);
                    return Err(Error::Runtime {
                        context: "run",
                        message: format!(
                            "'{}' could not be created closed (policy hold), so it was not started: {e}",
                            c.name
                        ),
                    });
                }
            }
            return reexec_into_netns(&id, &netns, &ip, &opts_copy, true, name_claim.as_ref());
        }
    }
    if let Some(pn) = &pod {
        // PERSIST THE MEMBERSHIP, and do it BEFORE the branch — the fourth time
        // this exact trap has been paid for in this repo (`-v` never persisted,
        // `-p` on a custom network, extra networks lost on restart). `Container`
        // has had a `pod` field all along, `describe` has always printed it, and
        // NOTHING ever assigned it: the only trace of membership on disk was a
        // label. Consequences, both measured: `container describe` on a pod
        // member showed no pod at all, and `cmd_start` — which rebuilds the spec
        // from the record — had no way to know it must re-enter the pod's shared
        // netns, so a member's `restart` died with `clone failed: EPERM` and left
        // it `Dead` with no path back.
        c.pod = Some(pn.clone());
        if reexec {
            attached_ip = std::env::var("DELONIX_REEXEC_IP").ok();
            // PERSIST IT. `c.ip` stayed `None` for every pod member: the branch
            // that assigns it only runs for a custom network. The record then
            // described a container with no address — so `describe` lied, and
            // anything rebuilding from the record (`ingress ls`, a firewall
            // reapply) had no address to work with. Fifth instance of the same
            // trap in this file.
            c.ip = attached_ip.clone();
        } else {
            // The address the pod REALLY got, carried on the member's labels by
            // `pod::create_pod` (`POD_IP_LABEL`) straight from the attach.
            //
            // BUG FIXED: this used to be `infra::container_ip(pn)`, whose own
            // doc-comment says "on the DEFAULT ingress network (10.200.A.B)" —
            // it derives the address from the netns name in a FIXED prefix and
            // never looks at the network the pod is actually on. For a pod on a
            // custom network the value was simply wrong, and it is what gets
            // persisted as `c.ip` and therefore what the internal DNS serves.
            // Measured: pod `p1` on network `audit` really held 10.250.0.2 while
            // its record said 10.200.0.2 — the address of a DIFFERENT pod on the
            // default bridge — so resolving `p1-a` handed callers the wrong
            // workload. `container_ip_on(prefix, id)` (the network-aware sibling)
            // existed all along; the sixth instance in this repo of the right
            // helper being there and never called.
            // The label KEY comes from the constant the writer uses, never a
            // second copy of the string: a literal here would keep working until
            // the day someone renames it there, and then fail silently by
            // falling back to the wrong-prefix guess this fix exists to remove.
            let pod_ip_prefix = format!("{}=", super::pod::POD_IP_LABEL);
            let ip = opts_copy
                .labels
                .iter()
                .find_map(|l| l.strip_prefix(&pod_ip_prefix).map(str::to_string))
                .unwrap_or_else(|| infra::container_ip(pn));
            let joined = reexec_into_netns(&id, pn, &ip, &opts_copy, false, name_claim.as_ref());
            // A `run --pod <name>` into a pod that does not exist fails deep in
            // the netns machinery ("Cannot open network namespace"), which says
            // nothing about WHY. If the join failed AND the pod has no members,
            // it is almost always a Docker/Podman user expecting `--pod` to
            // CREATE the pod. It does not — delonix pods are declarative
            // (ADR-0006), `--pod` only JOINS an existing one — so rewrite the
            // error to say exactly that. `create_pod`'s own first member never
            // lands here: its netns is already up, so the join succeeds. A pod
            // that HAS members but still failed keeps the real error (it is a
            // genuine fault, not a typo'd name).
            // `pn` is the NETNS name (`pod-<name>`); the pod membership lookup
            // and the message the operator reads both want the pod NAME they
            // typed, so derive it back off the known prefix.
            let pod_name = pn.strip_prefix("pod-").unwrap_or(pn);
            if joined.is_err() && !super::pod::exists(store, pod_name) {
                return Err(Error::Invalid(format!(
                    "pod '{pod_name}' does not exist — nothing to join. Delonix pods are DECLARATIVE: \
                     there is no `pod create --name`, and `run --pod` only JOINS an existing pod. \
                     Declare the pod and all its members in a `kind: Pod` manifest and create it \
                     with `delonix pod create -f <file>`, then `run --pod {pod_name}` joins it \
                     (`delonix get pods` lists them)."
                )));
            }
            return joined;
        }
    }
    c.ports = ports.clone();
    // Ports, and what a custom network carries (isolation, `--expose`, shaping),
    // before the workload starts — see `delonix_compute::network`.
    let mut notices = Vec::new();
    let wired = delonix_compute::network::wire_network(
        &opts_copy,
        &mut c,
        custom_net.as_deref(),
        attached_ip.as_deref(),
        &host_network,
        &mut notices,
    );
    print_notices(&notices);
    wired?;

    // DEFAULT rootless network (`--net private`, the unset default): the container
    // gets its own netns with a slirp4netns OUTBOUND uplink even with no published
    // ports — the Podman-rootless model, replacing the old `--net host` default.
    // `--net host` opts back into sharing the host netns; `-p` adds hostfwds on top
    // of the same slirp. On rootful this stays false (that path shares the host
    // netns as before and is governed separately). The slirp dies with the netns.
    let rootless_uplink = !reexec
        && net == "private"
        && custom_net.is_none()
        && pod.is_none()
        && runtime::is_rootless();
    // The ROOTFUL twin of the default `--net private`: with real privilege the
    // container gets its own netns wired to a host bridge with NAT egress (veth +
    // `dlxnat0` + MASQUERADE), the Podman-rootful model — slirp does not serve
    // rootful. Same gate as `rootless_uplink` but `!is_rootless()`; the two are
    // mutually exclusive. The bridge address is leased now so it persists in the
    // record and the `start` of a stopped container comes back on the same one.
    let rootful_uplink = !reexec
        && net == "private"
        && custom_net.is_none()
        && pod.is_none()
        && !runtime::is_rootless();
    // Namespace isolation is enforced in the holder's chains, which a container
    // on the rootful default uplink never passes through: a named namespace
    // there was recorded and isolated nothing.
    if rootful_uplink && namespace != "default" {
        return Err(Error::Invalid(super::po::tf(
            "namespace isolation is not implemented on the rootful default network — run '{name}' \
             on a network (`--net <network>`) to isolate it in namespace '{ns}'",
            &[("name", &c.name), ("ns", &namespace)],
        )));
    }
    let uplink_ip = if rootful_uplink {
        let ip = delonix_sdn::ipam::allocate(delonix_sdn::uplink::UPLINK_PREFIX, &id)?;
        c.ip = Some(ip.clone());
        Some(ip)
    } else {
        None
    };
    let launch = delonix_compute::launch::Launch {
        slirp_ports: delonix_compute::launch::slirp_ports(
            custom_net.is_some(),
            pod.is_some(),
            &ports,
        ),
        rootless_uplink,
        rootful_uplink,
        uplink_ip,
        rootfs,
        mounts,
        detach,
        tty: opts_copy.tty,
        stdin_open: opts_copy.stdin_open,
        second_pass: reexec,
        net_none: net == "none",
        custom_net: custom_net.clone(),
        pod: pod.is_some(),
        attached_ip: attached_ip.clone(),
        pod_infra_pid,
        pod_shared_pid,
        pod_pidns_pid,
        apparmor: apparmor_profile,
        log_path: c.log_path.clone(),
        replaces_record: false,
        auto_remove: rm,
    };
    // BEFORE the supervised branch (which returns): otherwise containers with
    // `--restart` would never emit `create`.
    delonix_node::events::emit(
        &super::util::state_root(),
        "container",
        "create",
        &c.id,
        &c.name,
        Some(&image),
    );
    // A detached start gets a SUPERVISOR that becomes the container's parent, so the
    // exit code is not lost; see `delonix_compute::launch::start`.
    unstarted.armed = false;
    // End of the parent pre_spawn region: `launch::start` hands off to `spawn`
    // (profiled separately by `delonix-linux::spawn_profile`). ADR-0095.
    super::prespawn::mark("record_net");
    super::prespawn::flush(&c.id);
    let (id_of, name_of) = (c.id.clone(), c.name.clone());
    let started = || {
        delonix_node::events::emit(
            &super::util::state_root(),
            "container",
            "start",
            &id_of,
            &name_of,
            Some(FIRST_START),
        );
    };
    let publish = || {
        if let Some(claim) = &name_claim {
            claim.release();
        }
        started();
    };
    let final_status =
        match with_host_workload_publishing(images, store, &publish, &started, |w| {
            delonix_compute::launch::start(&opts_copy, &mut c, &launch, w)
        })? {
            delonix_compute::launch::Started::Supervised => {
                // The supervisor takes the whole detached path, so this is where most
                // `-d` runs end — and where `--wait` used to be silently ignored.
                if wait_healthy {
                    wait_until_healthy(images, store, &id, wait_timeout)?;
                }
                return Ok(());
            }
            delonix_compute::launch::Started::Created(status) => status,
        };
    // A supervised start returned above, its supervisor honours `--rm`; a detached
    // start here is unsupervised (`RunOpts::no_supervisor`) and needs a watcher.
    if rm {
        if detach {
            if let RmWatcher::ForkFailed(errno) = spawn_rm_watcher(images, store, &c.id) {
                // The watcher did not arm: say so loudly and leave a persistent
                // trail, so a `--rm` container that will NOT be auto-removed is a
                // visible event, not a silent orphan. (The real D5(b) fix — marking
                // the record for a later reconciliation pass to reap — needs a
                // persisted `auto_remove` flag on the Container record, which lives
                // outside this file; this keeps the gap observable meanwhile.)
                let err = std::io::Error::from_raw_os_error(errno);
                super::output::warn(&super::po::tf(
                    "could not arm --rm cleanup for '{name}' ({err}); remove it manually with `delonix container rm -f {name}`",
                    &[("name", &c.name), ("err", &err.to_string())],
                ));
                delonix_node::events::emit(
                    &super::util::state_root(),
                    "container",
                    "rm-watcher-failed",
                    &c.id,
                    &c.name,
                    Some(&err.to_string()),
                );
            }
        } else {
            // foreground: `create_with` only returns after waitpid — remove right away.
            // `--rm`'s contract is the full cleanup of `rm -f`: the same function.
            let c = find(store, &id)?;
            destroy_container(images, store, &c, c.pid, true)?;
            // `--rm` still has to speak the container's exit code — a one-shot
            // job (`run --rm ... pg_dump`) is the single most common shape that
            // depends on it.
            propagate_exit_status(&final_status);
            return Ok(());
        }
    }
    if detach && !quiet {
        println!("{id}");
        // Death at birth: a successful `-d` with an already-dead init misleads —
        // the user would only find out when running `curl`/`ps` later. 400ms
        // are enough to catch the immediate crashes (bind <1024 on rootless
        // `--net host`, a broken entrypoint) without perceptibly delaying the
        // happy path. A warning with the most likely cause, not an error: the
        // container is registered and the logs have the full story.
        std::thread::sleep(std::time::Duration::from_millis(400));
        if let Ok(cur) = find(store, &id) {
            let dead = match cur.pid {
                // SAFETY: kill(pid, 0) sends no signal — it only tests existence.
                Some(p) => (unsafe { libc::kill(p, 0) } != 0),
                None => true,
            };
            if dead {
                super::output::warn(&super::po::tf(
                    "container '{name}' exited immediately — see `delonix container logs {name}`",
                    &[("name", &cur.name)],
                ));
                if runtime::is_rootless() && net == "host" {
                    super::output::warn(super::po::t(
                        "rootless `--net host` shares the host netns and cannot bind ports below 1024 — if the image binds one (nginx, httpd, ...), drop `--net host` (the default `--net private` gives the container its own netns) or publish it (`-p 8080:80`)",
                    ));
                }
            }
        }
    }
    // `--wait`: only after the container is registered and running — and after
    // the death-at-birth guard above, so as not to wait 60s for something that
    // has already died.
    if wait_healthy {
        wait_until_healthy(images, store, &id, wait_timeout)?;
    }
    if !detach {
        propagate_exit_status(&final_status);
    }
    Ok(())
}

/// Blocks until the image's `HEALTHCHECK` passes, or until the time limit.
///
/// Exists because everyone ends up writing `until curl ...; do sleep 2; done`
/// around a `run -d` — and writes it wrong (no limit, or probing something that
/// is not the service's real health). The command resolution is the SAME one
/// compose's `depends_on: service_healthy` uses (`image_health_argv`), so the
/// two cannot diverge.
///
/// With no `HEALTHCHECK` in the image it is an ERROR, not an instant return:
/// whoever asks for `--wait` is saying "do not continue until this serves", and
/// returning immediately would silently answer the wrong question.
pub(crate) fn wait_until_healthy(
    images: &ImageStore,
    store: &Store,
    id: &str,
    timeout_secs: u64,
) -> Result<()> {
    let c = find(store, id)?;
    // `--no-healthcheck` disabled it: there is nothing to wait for, and saying
    // so beats blocking on a probe the operator explicitly turned off.
    if c.no_healthcheck {
        return Err(Error::Invalid(format!(
            "--wait: container '{}' was started with --no-healthcheck — nothing to wait for",
            c.name
        )));
    }
    // Where "healthy" comes from. A `--health-cmd`/`--health-http`/`--health-tcp`
    // (or a `--health-interval` over an image HEALTHCHECK) built `c.health`, and a
    // continuous monitor drives it, writing `health_state` — so watch THAT. An
    // image HEALTHCHECK with no `--health-*` has no monitor, so probe it directly
    // (the original behaviour). Neither source: there is nothing to wait for.
    //
    // THE BUG this fixes: `--wait` used to consult ONLY the image's HEALTHCHECK,
    // so pairing it with a CLI `--health-*` was refused as "image declares no
    // HEALTHCHECK" — even though that probe works and reaches `healthy`; it just
    // lives on the monitor's `health_state`, not on the image.
    enum WaitProbe {
        Monitor,
        Image(ProbeKind),
    }
    let source = if c.health.is_some() {
        WaitProbe::Monitor
    } else {
        let Some(argv) = super::compose::image_health_argv(images, &c.image) else {
            return Err(Error::Invalid(format!(
                "--wait: '{}' has no health check — give one with --health-cmd, \
                 --health-http or --health-tcp, or use an image that declares a \
                 HEALTHCHECK (or drop --wait)",
                c.name
            )));
        };
        // Same self-limiting probe the monitor uses: one that hangs would
        // otherwise pin `--wait` past its own deadline, the one thing the flag
        // exists to prevent. The exec form (image `HEALTHCHECK ["CMD", …]`) runs
        // with NO `/bin/sh` — joining it into a shell string lost its argv.
        WaitProbe::Image(
            if argv.len() == 3 && argv[0] == "/bin/sh" && argv[1] == "-c" {
                ProbeKind::Shell(argv[2].clone())
            } else {
                ProbeKind::Exec(argv)
            },
        )
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let mut attempt: u32 = 0;
    loop {
        // Reload each round: the monitor writes `health_state` onto this record,
        // and the liveness check below needs the current pid.
        let cur = find(store, id)?;
        let healthy = match &source {
            WaitProbe::Monitor => {
                cur.health_state.as_ref().map(|s| s.health) == Some(Health::Healthy)
            }
            WaitProbe::Image(probe) => run_probe(&cur, probe, 30) == 0,
        };
        if healthy {
            return Ok(());
        }
        // It died while we waited: saying "did not become healthy in 60s" would
        // hide the real cause, which is in the logs.
        let dead = match cur.pid {
            // SAFETY: kill(pid, 0) sends no signal — it only tests existence.
            Some(p) => (unsafe { libc::kill(p, 0) } != 0),
            None => true,
        };
        if dead {
            return Err(Error::Invalid(format!(
                "--wait: container '{}' exited while waiting to become healthy \
                 — see `delonix container logs {}`",
                cur.name, cur.name
            )));
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Invalid(format!(
                "--wait: '{}' did not become healthy within {timeout_secs}s \
                 ({attempt} check(s)) — see `delonix container logs {}`",
                c.name, c.name
            )));
        }
        attempt += 1;
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// The shell exit code a terminal [`Status`] corresponds to, by the same
/// convention every container engine and shell uses.
pub(crate) fn exit_code_of(status: &Status) -> i32 {
    match status {
        Status::Failed(n) => *n,
        // Killed by a signal. We do not keep WHICH signal, and 137 (128+SIGKILL)
        // is both the overwhelmingly common case (OOM-kill, `stop` timeout) and
        // what `wait_to_status` already reports.
        Status::Crashed => 137,
        // `Stopped` is a clean exit 0; the non-terminal states cannot reach here
        // from a foreground run, and 0 is the safe reading if they somehow do.
        _ => 0,
    }
}

/// Makes the process exit with the container's own exit code.
///
/// **This is what made `container run` honest.** A foreground run used to return
/// `Ok(())` no matter how the workload ended: `exit 42`, `exit 1` and a failed
/// `execve` of the entrypoint all produced `$? = 0`, and so did a container that
/// never started at all (`failed to prepare the rootfs`, which the child reports
/// as 126). Every orchestrator, CI job and deploy step reading that exit
/// code was told "success" — a failed schema migration or a failed backup looked
/// fine until restore time.
///
/// Exiting the process directly, rather than threading a code back through
/// `Result`, is deliberate and is what docker/podman do: by the time we get here
/// the container is finished and any `--rm` cleanup has already run, and `main`
/// maps every `Err` onto exit 1 — which cannot express 42. A zero code returns
/// normally so the caller keeps its usual control flow.
pub(crate) fn propagate_exit_status(status: &Status) {
    let code = exit_code_of(status);
    if code == 0 {
        return;
    }
    // stdout is block-buffered when piped; `process::exit` runs no destructors.
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code);
}

// ---- Adapters for the unified `delonix workload` layer (ADR-0002, Phase 2a) ----
// Thin wrappers over the existing listing/stop/rm logic so `cmd/workload.rs` can
// drive containers uniformly WITHOUT reaching into this module's private helpers.

/// Rows for `delonix workload ls` — the container half. Reconciles status like
/// `container ps` (same `reconcile_with_diagnostics`, so a workload seen here
/// matches what `container ps` reports).
pub(crate) fn workload_rows() -> Result<Vec<super::workload::WorkloadRow>> {
    let (_images, store) = super::util::open_stores()?;
    let mut cs = store.list()?;
    cs.sort_by_key(|c| std::cmp::Reverse(c.created_unix));
    let mut rows = Vec::new();
    for c in cs.iter_mut() {
        reconcile_with_diagnostics(&store, c);
        let uptime = match c.status {
            Status::Running | Status::Paused => {
                c.pid_starttime.and_then(output::uptime_from_starttime)
            }
            _ => None,
        };
        rows.push(super::workload::WorkloadRow {
            kind: "container",
            name: c.name.clone(),
            status: fmt_status_of(c, uptime),
            info: output::display_ref(&c.image),
            namespace: c.namespace.clone(),
        });
    }
    Ok(rows)
}

/// `true` if a container with this exact NAME exists (workload routing is by
/// name, not id-prefix — deliberately unambiguous).
pub(crate) fn workload_owns(name: &str) -> Result<bool> {
    let (_images, store) = super::util::open_stores()?;
    Ok(store.list()?.iter().any(|c| c.name == name))
}

pub(crate) fn workload_stop(name: &str) -> Result<()> {
    let (_images, store) = super::util::open_stores()?;
    cmd_stop(&store, name, 10)
}

pub(crate) fn workload_remove(name: &str, force: bool) -> Result<()> {
    let (images, store) = super::util::open_stores()?;
    cmd_rm(&images, &store, name, force)
}

pub(crate) fn workload_describe(name: &str) -> Result<()> {
    let (_images, store) = super::util::open_stores()?;
    cmd_describe(&store, &[name.to_string()])
}

/// Reconciles `c`'s status and, if it just flipped to `Crashed` in THIS call, records a
/// best-effort forensic snapshot (see [`record_crash_forensics`]). Same idiom as the
/// repeated `if reconcile_status(c) { store.update(...) }` seen throughout this file —
/// used at the handful of call sites (`ls`, `describe`, `start`) a human/kubelet is
/// actually likely to observe a fresh crash from first; other sites (`dash`, the `--rm`
/// watcher) keep the plain call, since `crash_reason`/`crashed_at` are set either way
/// (they live on `reconcile_status` itself) and duplicate forensics/events would be
/// wasted work, not wrong — the guard below only fires once per crash regardless of
/// which caller happens to be first.
pub(crate) fn reconcile_with_diagnostics(store: &Store, c: &mut Container) -> bool {
    let live_pid = c.pid;
    // The ONE reconciliation of this call: a single `/proc` read and a single
    // `now_unix()` for `crashed_at`. The lock-free probe also keeps the `ps`/`dash`
    // fast path cheap — a still-running container reconciles to "no change" and we
    // never touch the store lock.
    if !runtime::reconcile_status(c) {
        return false;
    }
    // The process is gone and the record is about to forget its pid — the one
    // thing that names the slirp that served it. A container with no supervisor
    // has nobody else to release it: the slirp does not exit with its target,
    // and it went on holding the host port, so the next `start` was refused.
    if let (Some(pid), None) = (live_pid, c.pid) {
        delonix_sdn::run_network::reap_own_slirp(c, pid);
    }
    // Persist the transition we just observed — WITHOUT reconciling a second time.
    // The previous version handed `reconcile_status` to `store.update`, which
    // re-read the still-`Running` on-disk record under the lock and reconciled
    // AGAIN: a second `/proc` read and a second `now_unix()`, with the first (true)
    // observed instant thrown away. We now carry the already-decided fields down
    // with `apply_reconciled`, which also refuses to clobber a record a concurrent
    // writer (a restart with a fresh pid) has moved on — the lost-update guard the
    // store lock exists for.
    let observed = c.clone();
    *c = match store.update(&c.id, |disk| apply_reconciled(disk, live_pid, &observed)) {
        Ok(persisted) => persisted,
        // Store unavailable: keep the single reconciliation we already computed in
        // memory, so the caller still sees a coherent status (best-effort, as before).
        Err(_) => observed,
    };
    if matches!(c.status, Status::Crashed) {
        record_crash_forensics(c);
    }
    true
}

/// Carries the fields a reconciliation ALREADY decided (`status`, `crash_reason`,
/// `crashed_at`, `pid`) onto the on-disk `disk` record, instead of reconciling it a
/// second time — so the persisted `crashed_at` is the instant observed FIRST and
/// `/proc` is read once, not twice (see [`reconcile_with_diagnostics`]).
///
/// `live_pid` is the init pid seen BEFORE the reconcile — the incarnation we
/// observed. The write is refused (`false`, aborting `store.update`) when the
/// on-disk record is no longer that incarnation: a concurrent `start`/restart gave
/// it a different pid, or another reconcile already moved it off a live state. That
/// way a stale `Crashed` snapshot can never overwrite a freshly running container.
fn apply_reconciled(disk: &mut Container, live_pid: Option<i32>, observed: &Container) -> bool {
    if disk.pid != live_pid || !matches!(disk.status, Status::Running | Status::Paused) {
        return false;
    }
    disk.status = observed.status.clone();
    disk.crash_reason = observed.crash_reason.clone();
    disk.crashed_at = observed.crashed_at;
    disk.pid = observed.pid;
    true
}

/// Best-effort forensics for a container that just flipped to `Crashed`: a short
/// `container crashed` line in `system events` (see `events.rs` on why it stays short)
/// plus the tail of the container's log saved alongside it
/// (`<root>/containers/<id>/crash-<ts>.log`) — since the engine is never this
/// process's real parent (see ARCHITECTURE), this is the only forensic trail available;
/// there is no captured exit code/signal to fall back on. Never fails the caller.
fn record_crash_forensics(c: &Container) {
    let (Some(reason), Some(ts)) = (c.crash_reason.as_deref(), c.crashed_at) else {
        return;
    };
    let root = super::util::state_root();
    let dir = root.join("containers").join(&c.id);
    const TAIL_BYTES: u64 = 8 * 1024;
    let log_path = dir.join("log");
    let tail = std::fs::metadata(&log_path).ok().and_then(|meta| {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(&log_path).ok()?;
        f.seek(SeekFrom::Start(meta.len().saturating_sub(TAIL_BYTES)))
            .ok()?;
        let mut buf = String::new();
        f.read_to_string(&mut buf).ok()?;
        Some(buf)
    });
    let snapshot = format!(
        "reason={reason}\ncrashed_at={}\n\n--- tail of the container log ---\n{}\n",
        output::fmt_local(ts),
        tail.as_deref().unwrap_or("<no log>")
    );
    let _ = std::fs::write(dir.join(format!("crash-{ts}.log")), snapshot);
    delonix_node::events::emit(&root, "container", "crashed", &c.id, &c.name, Some(reason));
}

/// Outcome of arming the `--rm` watcher — a value the caller MUST inspect, so a
/// failed `fork` is surfaced instead of silently dropped.
#[derive(Debug, PartialEq, Eq)]
enum RmWatcher {
    /// A watcher child was forked; it will clean up when the container stops.
    Armed,
    /// `fork` failed (carries `errno`). No watcher exists: the `--rm` container will
    /// NOT be auto-removed, and its record + rootfs would be left behind. The caller
    /// turns this into a visible warning + event rather than an orphan nobody noticed.
    ForkFailed(i32),
}

/// What [`spawn_rm_watcher`] must do with a raw `fork()` return in the PARENT —
/// isolated so the decision (crucially the "-1 is NOT silent" rule) is unit-testable
/// without actually forking. A non-negative return means the child exists (`Armed`);
/// `-1` means `fork` failed and the caller MUST act on it.
fn rm_watcher_outcome(fork_ret: libc::pid_t, errno: i32) -> RmWatcher {
    if fork_ret < 0 {
        RmWatcher::ForkFailed(errno)
    } else {
        RmWatcher::Armed
    }
}

/// `--rm` in detached mode: with no daemon, removal is done by a dedicated
/// **watcher** — a detached process (setsid, stdio to /dev/null) that polls the
/// container's state ~1x/s via `reconcile_status` and, once it stops running, does
/// the same cleanup as `rm -f`. It dies afterwards; one watcher per `--rm` container.
///
/// Returns [`RmWatcher`]: `Armed` once the child is forked, or `ForkFailed(errno)`
/// if `fork()` returned -1 — which the caller MUST surface. Swallowing that -1 (the
/// old behaviour) left the parent believing cleanup was scheduled when it was not.
#[must_use]
fn spawn_rm_watcher(images: &ImageStore, store: &Store, id: &str) -> RmWatcher {
    // SAFETY: fork of a single-threaded process (CLI); the child only polls and exits.
    let fork_ret = unsafe { libc::fork() };
    if fork_ret < 0 {
        // `fork() == -1`: the PARENT keeps running. Returning silently here is the
        // bug — the `--rm` container then has NO watcher and is never cleaned up.
        // Hand the errno back so the caller can make the missing cleanup visible.
        return rm_watcher_outcome(
            fork_ret,
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
        );
    }
    if fork_ret == 0 {
        // SAFETY: in the forked watcher child: `setsid` has no preconditions, `/dev/null` is a
        // static C string, and the fd is checked before `dup2` onto 0/1/2 and closed once.
        unsafe {
            libc::setsid();
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            if null >= 0 {
                libc::dup2(null, 0);
                libc::dup2(null, 1);
                libc::dup2(null, 2);
                if null > 2 {
                    libc::close(null);
                }
            }
        }
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let Ok(mut c) = find(store, id) else {
                std::process::exit(0)
            };
            let _ = runtime::reconcile_status(&mut c);
            if !matches!(
                c.status,
                delonix_model::records::Status::Running | delonix_model::records::Status::Paused
            ) {
                let _ = destroy_container(images, store, &c, c.pid, true);
                std::process::exit(0);
            }
        }
    }
    // Parent, `fork_ret > 0`: the watcher child is live (the child branch above
    // never returns — it loops until it `exit`s). `rm_watcher_outcome` keeps the
    // Armed/ForkFailed decision in one testable place.
    rm_watcher_outcome(fork_ret, 0)
}

/// Short ID, like `docker ps`'s (12 chars).
pub(crate) fn short_id(id: &str) -> &str {
    &id[..12.min(id.len())]
}

/// STATUS column in `docker ps` style: "Up 5 minutes", "Exited (0)".
/// `uptime` is the time since init started (`None` if unknown — a stopped
/// container has no process to read it from).
/// `true` when a `Crashed` record only means "the process is gone and nobody was
/// its parent to collect the code" — as opposed to a death this process actually
/// observed via `waitpid`.
///
/// The distinction is the honest half of a documented architectural limit: for a
/// detached container the engine is never the real parent, so `reconcile_status`
/// can see THAT it died but never WHY. It marks such records with
/// `crash_reason = "process_gone"`. Everything downstream used to flatten that
/// into "Dead" and a fabricated exit code of 137 — telling the operator a clean
/// `exit 43` had been SIGKILLed. We do not have the code; saying so is the fix.
pub(crate) fn exit_code_unknown(c: &Container) -> bool {
    matches!(c.status, Status::Crashed) && c.crash_reason.as_deref() == Some("process_gone")
}

fn fmt_status(status: &Status, uptime: Option<u64>) -> String {
    let up = || match uptime {
        Some(s) => format!("Up {}", output::fmt_duration_secs(s)),
        // Running with no readable uptime: the record is old (no `pid_starttime`)
        // or init's /proc isn't readable. We don't invent a duration.
        None => "Up".to_string(),
    };
    match status {
        Status::Created => "Created".to_string(),
        Status::Running => up(),
        Status::Paused => format!("{} (Paused)", up()),
        // Without a `finished_at` on `Container`, there's no way to say "how long
        // ago" it exited — docker would show "Exited (0) 2 minutes ago". Better to
        // show less than to fabricate a time from `created_unix`.
        Status::Stopped => "Exited (0)".to_string(),
        Status::Failed(code) => format!("Exited ({code})"),
        Status::Crashed => "Dead".to_string(),
    }
}

/// [`fmt_status`] for a real record, so it can tell an observed death from one
/// whose exit code was never captured.
///
/// A container that exited on its own while detached shows `Exited (unknown)` —
/// not `Dead`, which reads as "killed", and not `Exited (137)`, which is a
/// number we do not have. `Dead` stays for the cases where something really did
/// kill it (OOM, an external SIGKILL), which `crash_reason` distinguishes.
fn fmt_status_of(c: &Container, uptime: Option<u64>) -> String {
    if exit_code_unknown(c) {
        return "Exited (unknown)".to_string();
    }
    // The column an operator reads to find out why a container is down. «Dead»
    // alone reads the same for an OOM and for an external `kill -9`, and those
    // two have opposite fixes (raise `-m`, or find who sent the signal).
    if c.crash_reason.as_deref() == Some(delonix_linux::OOM_KILLED)
        && matches!(c.status, Status::Crashed | Status::Failed(_))
    {
        return format!("{} (OOMKilled)", fmt_status(&c.status, uptime));
    }
    let base = fmt_status(&c.status, uptime);
    // A running process whose mounts were never seen finished is not the same
    // as «Up»: entering it is refused until they are (`require_mounted`), and
    // the column is where an operator looks first.
    if matches!(c.status, Status::Running) && c.mount_pending && c.is_live() {
        return format!("{base} (mounting)");
    }
    // Health only qualifies a RUNNING container. Appending "(healthy)" to
    // `Exited (0)` would be reporting the last thing we saw as if it were still
    // true — the exact silent-staleness this column exists to prevent.
    match (&c.status, &c.health_state) {
        (Status::Running, Some(h)) => format!("{base} ({})", h.health),
        _ => base,
    }
}

/// ACTIVATION column: the public endpoint a socket unit holds for this
/// workload while it sleeps, or `-`.
///
/// The one column in this table whose emptiness is information: a dash means
/// the workload has NOT opted in to being stopped when idle, and no reclaim
/// pass will stop it (ADR-0129 F5b/F5c). On a host where nothing has opted in
/// the whole column is dashes and `Table::drop_uninformative` removes it.
fn fmt_activation(c: &Container) -> String {
    let held: Vec<&str> = c
        .activation_public
        .iter()
        .chain(c.pod_activation.iter().map(|p| &p.public))
        .map(String::as_str)
        .collect();
    if held.is_empty() {
        return "-".to_string();
    }
    held.join(",")
}

/// PORTS column in `docker ps` style: `8080->80/tcp`, comma-separated.
///
/// The host address IS printed, Docker-style (`127.0.0.1:8080->80/tcp`), because
/// since the publish boundary resolves and stores it the address in the spec is a
/// FACT rather than a guess. What is still never invented is an address for a spec
/// that does not carry one: that is a record written before the address was
/// persisted, where the effective bind genuinely is not known from the record, and
/// printing a fixed `0.0.0.0` there would be an exposure claim that could be false
/// — in a column read precisely to decide whether something is exposed.
fn fmt_ports(ports: &[String]) -> String {
    ports
        .iter()
        .map(|p| {
            // The engine's parser, never a raw `split_once(':')` — the
            // `hostIp:hostPort:contPort` form has TWO colons, and cutting at the
            // first one reads `127.0.0.1` as the host port and `19555:80` as the
            // container port. Measured: a loopback-only service showed up as
            // `127.0.0.1->19555:80/tcp` in the column read precisely to decide
            // what is exposed.
            // Only when there really is a host port. `parse_publish_addr` accepts a
            // bare port and returns it on BOTH ends, which made `"80"` print
            // `80->80/tcp` instead of `80/tcp` — caught by the test covering the
            // older forms, and the reason it covers the boring case too.
            let without_proto = p.split_once('/').map(|(s, _)| s).unwrap_or(p.as_str());
            if without_proto.contains(':') {
                if let Ok((addr, hp, cp, proto)) = delonix_sdn::parse_publish_addr(p) {
                    return match addr {
                        // With an explicit address the Docker form is printed
                        // (`127.0.0.1:8080->80/tcp`): here the address is a FACT, it
                        // came from the spec, and it is the most important thing in
                        // this column.
                        Some(a) => format!("{a}:{hp}->{cp}/{proto}"),
                        // No address means a record from BEFORE the address was
                        // persisted: the deliberate omission of `0.0.0.0` stands —
                        // see the doc comment above. A publish made by this version
                        // never lands here.
                        None => format!("{hp}->{cp}/{proto}"),
                    };
                }
            }
            let (spec, proto) = match p.split_once('/') {
                Some((s, pr)) => (s, pr),
                None => (p.as_str(), "tcp"),
            };
            // Container port only (published without a fixed host port).
            format!("{spec}/{proto}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `container ps -o json` row (ADR-0005): stable keys mirroring the columns, with
/// machine-friendly values (full `id`, `created_unix` as a number, raw command/image).
#[derive(serde::Serialize)]
struct ContainerLsRow {
    id: String,
    image: String,
    command: String,
    created_unix: u64,
    status: String,
    ports: String,
    /// The public endpoint an activation socket holds for this workload
    /// (ADR-0129 F5b); absent when it has not opted in. The sibling of
    /// `ports`, never a substitute: `ports` is the PRIVATE port the workload
    /// holds itself, and reading only one of the two gives an endpoint that
    /// either no client uses or nothing answers on while it sleeps.
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_public: Option<String>,
    name: String,
    restarts: u32,
    /// Only populated when `-s/--size` is passed — a directory walk per
    /// container is not something a plain `ls` should pay for by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    /// What a browser can open for this container (ADR-0048); absent when nothing is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    services: Vec<super::svc::SvcRow>,
    /// Only with `--credentials` (ADR-0048 D4).
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<super::credentials::View>,
}

/// How many times a container has been restarted, counted from the event log.
/// Same source `cluster ls`'s LAST RESTART column already reads, read once for
/// every container instead of once per row.
///
/// The first start of a container, by `run` or by `start` after `create`, says so
/// ([`FIRST_START`]) and is not a restart. Every other `"start"` is one: from
/// `container start`/`restart`, or from the restart-policy supervisor.
fn restart_counts(root: &std::path::Path) -> std::collections::HashMap<String, u32> {
    let mut counts: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for e in delonix_node::events::read(root) {
        if e.kind == "container" && e.action == "start" && e.detail.as_deref() != Some(FIRST_START)
        {
            *counts.entry(e.id).or_insert(0) += 1;
        }
    }
    counts
}

/// Whether a container is listed by `container ps` WITHOUT `-a`: the running
/// ones, as `docker ps` and `podman ps` list them (a paused container is still
/// running there). The `--help` and `docs/cli-stability.md` promise exactly this.
///
/// Until 2026-10-11 the rule was the opposite shape — hide only `Failed` and
/// `Crashed` — so a container stopped by `stop`, or one that exited 0 by itself,
/// stayed in the default listing while one that exited 3 did not: the same
/// situation listed or hidden by its exit code. The battery check that waits for
/// a stopped container to leave `ps` could never pass, and was skipping every
/// round. The Docker API's `GET /containers/json` uses this same function.
pub(crate) fn listed_without_all(status: &Status) -> bool {
    matches!(status, Status::Running | Status::Paused)
}

/// The optional columns of `container ps`.
struct PsColumns {
    /// `-s`: the writable layer's size.
    size: bool,
    /// `--credentials`, holding whether `--reveal` was given too.
    credentials: Option<bool>,
}

fn cmd_ps(
    images: &ImageStore,
    store: &Store,
    all: bool,
    quiet: bool,
    format: super::output::OutputFormat,
    namespace: Option<&str>,
    columns: PsColumns,
) -> Result<()> {
    let PsColumns { size, credentials } = columns;
    let format = super::config::resolve_output(&super::util::state_root(), format);
    let mut cs = store.list()?;
    // The filter runs BEFORE anything else reads the list — `--namespace` that
    // narrowed the table and left the JSON, the `--quiet` ids or the counts
    // untouched would be a flag that works in one output and not in another,
    // which is worse than no flag at all.
    if let Some(ns) = namespace {
        cs.retain(|c| {
            let owner = if c.namespace.is_empty() {
                "default"
            } else {
                &c.namespace
            };
            owner == ns
        });
    }
    // Stable, useful order: most recent first, like `docker ps`.
    cs.sort_by_key(|c| std::cmp::Reverse(c.created_unix));
    // Reconcile + apply the `--all` filter once, then render in the chosen format.
    // `update` (flock) and not `save`: the CRI is concurrent and may be
    // reconciling the same container right now — see `Store::update`.
    let mut included: Vec<Container> = Vec::new();
    for mut c in cs {
        reconcile_with_diagnostics(store, &mut c);
        if !all && !listed_without_all(&c.status) {
            continue;
        }
        included.push(c);
    }
    let uptime_of = |c: &Container| match c.status {
        Status::Running | Status::Paused => c.pid_starttime.and_then(output::uptime_from_starttime),
        _ => None,
    };
    let restarts = restart_counts(&super::util::state_root());
    let svc_index = super::svc::SvcIndex::load();
    if format == super::output::OutputFormat::Json {
        let rows: Vec<ContainerLsRow> = included
            .iter()
            .map(|c| ContainerLsRow {
                id: c.id.clone(),
                image: output::display_ref(&c.image),
                command: c.command.join(" "),
                created_unix: c.created_unix,
                status: fmt_status_of(c, uptime_of(c)),
                ports: fmt_ports(&c.ports),
                activation_public: c.activation_public.clone(),
                name: c.name.clone(),
                restarts: restarts.get(&c.id).copied().unwrap_or(0),
                size_bytes: size
                    .then(|| container_writable_dir(images, &c.id))
                    .flatten()
                    .map(|dir| super::volume::measured_usage(&dir))
                    .and_then(|u| u.is_complete().then_some(u.bytes)),
                services: svc_index.rows(&c.name, &c.namespace, c.ip.as_deref()),
                credentials: credentials.map(|reveal| super::credentials::of_container(c, reveal)),
            })
            .collect();
        return output::print_json(&rows);
    }
    if quiet {
        for c in &included {
            println!("{}", short_id(&c.id));
        }
        return Ok(());
    }
    let mut headers: Vec<&str> = vec![
        "CONTAINER ID",
        "IMAGE",
        "COMMAND",
        "CREATED",
        "STATUS",
        "PORTS",
        // Next to PORTS and not inside it: where nothing is activated this
        // column is all dashes and `drop_uninformative` takes it away, and
        // where something is, the operator reads the endpoint clients use
        // beside the one the workload holds — instead of one cell to parse.
        "ACTIVATION",
        "RESTARTS",
        "NAMES",
    ];
    if size {
        headers.push("SIZE");
    }
    if credentials.is_some() {
        headers.push("USER");
        headers.push("PASSWORD");
    }
    // Last, and it hides itself on a host that uses no namespaces — see
    // `output::namespace_cell`. Until it existed, the boundary the engine
    // enforces in nftables was invisible in the listing an operator reads
    // most.
    headers.push("SVC");
    headers.push("NAMESPACE");
    let mut t = output::Table::new(&headers);
    for c in &included {
        let mut row = vec![
            short_id(&c.id).to_string(),
            // `display_ref` strips the `@sha256:…` when there's a tag: a
            // `kindest/node:v1.34.0@sha256:7416a61b…` (84 chars) pushed all the
            // columns off the screen and the digest says nothing to the reader.
            output::truncate(&output::display_ref(&c.image), 30),
            output::truncate(&format!("\"{}\"", c.command.join(" ")), 22),
            output::fmt_age(c.created_unix),
            fmt_status_of(c, uptime_of(c)),
            output::truncate(&fmt_ports(&c.ports), 28),
            fmt_activation(c),
            restarts.get(&c.id).copied().unwrap_or(0).to_string(),
            c.name.clone(),
        ];
        if size {
            let cell = container_writable_dir(images, &c.id)
                .map(|dir| super::volume::measured_usage(&dir))
                .map(|u| super::volume::fmt_size_cell(&u))
                .unwrap_or_else(|| "-".to_string());
            row.push(cell);
        }
        if let Some(reveal) = credentials {
            let (user, password) = super::credentials::of_container(c, reveal).cells();
            row.push(user);
            row.push(password);
        }
        row.push(super::svc::cell(&svc_index.rows(
            &c.name,
            &c.namespace,
            c.ip.as_deref(),
        )));
        row.push(output::namespace_cell(&c.namespace, namespace.is_some()));
        t.row(row);
    }
    // `drop_uninformative` below removes a column of dashes, and USER/PASSWORD
    // are one when nothing listed has a known login. Asked for and absent
    // would read as the flag not working, so it is said.
    if credentials.is_some()
        && included
            .iter()
            .all(|c| super::credentials::of_container(c, false).source == "none")
    {
        eprintln!(
            "{}",
            super::po::t(
                "note: no container listed has a known login (none declares `credentials:` and no image is in the catalogue)"
            )
        );
    }
    // Drops NAMESPACE on a host where every row would say `default` — the
    // column exists to show a boundary, and a column of dashes shows none.
    t.drop_uninformative().print();
    Ok(())
}

/// Apply `f` to each ID, continuing with the rest if one fails (docker
/// semantics: `rm a b c` removes what it can and returns the first error at the end).
pub(crate) fn for_each_id(ids: &[String], mut f: impl FnMut(&str) -> Result<()>) -> Result<()> {
    // Same reasoning as the i18n note below: exiting here bypasses `main.rs`, so
    // the exit-code classification has to be applied here too or a batched
    // command would answer 1 where the same command with ONE id answers 4.
    let mut codes: Vec<i32> = Vec::new();
    for id in ids {
        if let Err(e) = f(id) {
            // Each failure exits HERE with the id's context; returning the error made
            // main print it a second time, without context (duplicated message).
            // BUG FIXED (i18n gap): this bypassed `main.rs`'s error printer entirely
            // (exits before `run()` ever returns), so it never went through
            // `po::t_dyn` — every batched `stop`/`rm`/... failure stayed in EN
            // even under `--l18n=pt`, unlike a single-id failure of the same command.
            eprintln!(
                "{id}: [{}] {}",
                delonix_model::codes::label(e.number()),
                super::po::t_dyn(&e.to_string())
            );
            codes.push(super::exitcode::for_error(&e));
        }
    }
    if !codes.is_empty() {
        std::process::exit(super::exitcode::merge(&codes));
    }
    Ok(())
}

/// Does the policy require supervision? (`no` needs no supervisor at all.)
/// Validates `--cpu-weight`/`--io-weight` against the range their own `--help`
/// promises (1–10000, which is also the kernel's).
///
/// Measured 2026-09-07: `0`, `99999` and `abc` were all accepted with rc=0 and
/// all produced `cpu.weight = 100` — the kernel default. The flag documented a
/// range it did not enforce, and out-of-range meant "ignored", which reads as
/// "applied" from the outside.
pub(crate) fn parse_cgroup_weight(s: &str) -> std::result::Result<String, String> {
    match s.parse::<u32>() {
        Ok(n) if (1..=10_000).contains(&n) => Ok(s.to_string()),
        _ => Err(format!("'{s}': weight must be a number from 1 to 10000")),
    }
}

/// Validates Docker/Podman `--cpu-shares` against its own range (2–262144).
/// The value stays verbatim here; the shares→`cpu.weight` conversion happens in
/// [`run_opts_from_args`] so that a native `--cpu-weight` can still win.
pub(crate) fn parse_cpu_shares(s: &str) -> std::result::Result<String, String> {
    match s.parse::<u64>() {
        Ok(n) if (2..=262_144).contains(&n) => Ok(s.to_string()),
        _ => Err(format!(
            "'{s}': cpu-shares must be a number from 2 to 262144"
        )),
    }
}

/// Converts a validated Docker/Podman cpu-shares value to the equivalent cgroup
/// v2 `cpu.weight`, using the mapping `weight = 1 + ((shares-2)*9999)/262142`
/// clamped to 1–10000. Shares 2 map to 1 and 262144 to 10000.
pub(crate) fn cpu_shares_to_weight(shares: &str) -> String {
    // `shares` already passed `parse_cpu_shares`, so it is in 2..=262144.
    let shares: u64 = shares.parse().unwrap_or(2).clamp(2, 262_144);
    let weight = 1 + ((shares - 2) * 9999) / 262_142;
    weight.clamp(1, 10_000).to_string()
}

/// Validates Docker/Podman `--blkio-weight` against its own range (10–1000).
/// The value passes through to `io.weight` unchanged.
pub(crate) fn parse_blkio_weight(s: &str) -> std::result::Result<String, String> {
    match s.parse::<u32>() {
        Ok(n) if (10..=1000).contains(&n) => Ok(s.to_string()),
        _ => Err(format!(
            "'{s}': blkio-weight must be a number from 10 to 1000"
        )),
    }
}

/// Validates Docker/Podman `--oom-score-adj` against the kernel's range
/// (-1000 to 1000). The value feeds the existing `oom_score_adj` write.
pub(crate) fn parse_oom_score_adj(s: &str) -> std::result::Result<i32, String> {
    match s.parse::<i32>() {
        Ok(n) if (-1000..=1000).contains(&n) => Ok(n),
        _ => Err(format!(
            "'{s}': oom-score-adj must be a number from -1000 to 1000"
        )),
    }
}

/// Parses `--hugepage-limit`'s `<page_size>=<limit_bytes>` (ADR 0038 item 3).
/// Internal-only flag: a malformed value refuses at parse, never reaching the
/// CRI-side path validation that exists for the kubelet's own wire format.
fn parse_hugepage_limit(s: &str) -> std::result::Result<(String, u64), String> {
    let (size, limit) = s
        .split_once('=')
        .ok_or_else(|| format!("'{s}': expected <page_size>=<limit_bytes>"))?;
    let limit = limit
        .parse::<u64>()
        .map_err(|_| format!("'{s}': limit is not a number of bytes"))?;
    Ok((size.to_string(), limit))
}

/// Parses `--unified`'s `<cgroup file>=<value>` (ADR 0038 item 3).
fn parse_unified_entry(s: &str) -> std::result::Result<(String, String), String> {
    let (key, value) = s
        .split_once('=')
        .ok_or_else(|| format!("'{s}': expected <cgroup file>=<value>"))?;
    Ok((key.to_string(), value.to_string()))
}

/// Validates `--restart` at the CLI boundary, so a typo is refused instead of
/// producing a container that never comes back.
///
/// Measured 2026-09-07: `--restart talvez` was ACCEPTED (rc=0) and left
/// `restart_policy: null` in the record — `policy_supervised` does not recognise
/// it, so no policy was stored and nothing ever restarted the container. A
/// misspelling (`alwyas`, `on-failre`) produced a service that never comes back
/// up, silently, while the operator believed a supervisor was configured. Of
/// everything in that class this is the one with the sharpest edge: the others
/// waste resources, this one loses availability.
///
/// A plain `ValueEnum` cannot express it — `on-failure` takes an optional
/// `:max` — so the grammar is checked here, in one place, and the message lists
/// what is valid rather than only saying what was not.
/// The published shape of a restart policy, for `docs/schema/v1/delonix.json`.
/// A `pattern` and not an `enum`, because `on-failure` takes a `:max`.
pub(crate) const RESTART_POLICY_PATTERN: &str =
    "^(no|always|unless-stopped|on-failure(:[1-9][0-9]*)?)$";

pub(crate) fn parse_restart_policy(s: &str) -> std::result::Result<String, String> {
    let (name, max) = match s.split_once(':') {
        Some((n, m)) => (n, Some(m)),
        None => (s, None),
    };
    match (name, max) {
        ("no" | "always" | "unless-stopped", None) => Ok(s.to_string()),
        ("on-failure", None) => Ok(s.to_string()),
        // `on-failure:0` would mean "retry zero times", which is `no` written the
        // long way; refusing it keeps one spelling per meaning.
        ("on-failure", Some(m)) => match m.parse::<u32>() {
            Ok(n) if n > 0 => Ok(s.to_string()),
            _ => Err(format!(
                "'{s}': the retry count after `on-failure:` must be a positive number (e.g. on-failure:3)"
            )),
        },
        ("no" | "always" | "unless-stopped", Some(_)) => Err(format!(
            "'{s}': only `on-failure` takes a `:max` (e.g. on-failure:3)"
        )),
        _ => Err(format!(
            "'{s}': not a restart policy — use no, always, unless-stopped, on-failure or on-failure:<max>"
        )),
    }
}

#[cfg(test)]
pub(crate) use delonix_compute::launch::policy_supervised;

// Should this `run` fork a supervisor?
//
// **This is what makes a detached container's exit code knowable at all.**
// `waitpid` is the only source of a real exit status and the kernel grants it
// to the PARENT alone. A plain `run -d` had no lasting parent: the CLI exited,
// the container was reparented to `init`, and the status died with it — so
// `ps -a` could only ever say `Exited (unknown)` and `wait` had to refuse. Any
// CI job, migration, backup or health probe driven through that path could not
// tell success from failure.
//
// The supervisor already existed; it was simply gated on a restart policy. With
// no policy `should_restart` returns `false`, so it does exactly one useful
// thing — `wait_and_record` the true code, emit `die`, exit — and costs one
// short-lived process that goes away with the container.
//
// **This does not cross the daemonless line, despite appearances.** Daemonless
// here means *no central daemon* — no `dockerd` that owns every container and
// takes them all down with it. A supervisor per container is the standard
// daemonless design: Podman is daemonless and runs a `conmon` per container for
// this precise reason. This engine already keeps persistent per-node processes
// (the netns holder, slirp) and already forked this very supervisor for
// `--restart`.
//
// `forkable` is the one real constraint. `run_supervised` does a bare `fork()`
// of a process it assumes is single-threaded; that holds for the CLI and NOT
// for the `serve docker-api` server, which is why that path already refuses
// `--restart`. It keeps the old behaviour rather than risking a fork from a
// multi-threaded process — an honest, documented gap instead of a crash.
pub(crate) use delonix_compute::launch::should_supervise;

/// **Closes the known limitation of `--net <network>` in rootless.**
///
/// The problem: `infra::attach_container` creates the NAMED netns on the holder's
/// side (`ip netns add`, inside its `unshare --user --map-auto --net --mount`).
/// The container tried to join via `setns("/run/netns/<x>")` and always failed
/// with "pod netns unavailable" — for TWO reasons, not one:
///   1. `/run/netns/<x>` lives in the **holder's mount namespace**: from outside
///      the path doesn't even exist (the `open` fails before there's any `setns`);
///   2. even if it did, the netns is **owned by the holder's userns** — without
///      privilege in that userns, the `setns` would be refused.
///
/// Neither is solvable from inside `container_init`: you have to ENTER the
/// holder's userns+mountns BEFORE the container exists.
///
/// The solution (the one `delonix-sdn`'s doc already pointed to, with nobody
/// wiring it up): re-execute the binary itself through `infra::join_argv` —
/// `nsenter -t <holder> -U -m -n --preserve-credentials -- ip netns exec <netns>`
/// — and run the SAME command there. The 2nd pass is born inside the right
/// userns+netns, so it creates no new namespaces (`inherit_userns`).
///
/// The `DELONIX_REEXEC_ID` distinguishes the two passes AND carries the id:
/// without it the 2nd pass would generate a new id and the netns created in the
/// 1st would be orphaned.
/// How `--net container:<name>` reaches the target's network namespace.
enum NetJoin {
    /// The target has a NAMED SDN netns (`sanitize(id)`) — the one the pod/custom
    /// re-exec enters. `netns` is the id to hand `join_argv` (it sanitizes), `ip`
    /// the target's address, shared with the joiner.
    Named { netns: String, ip: String },
    /// The target runs in the host (session) netns; the joiner runs there too,
    /// with no re-exec.
    Host,
}

/// Resolves the target of a `--net container:<name>`: it must exist and be
/// RUNNING (its netns only exists while it runs). Resolved in the joiner's
/// namespace first — names are unique per namespace — then by a bare lookup for
/// an id/prefix or a node without namespaces.
fn find_net_join_target(store: &Store, name: &str, namespace: &str) -> Result<Container> {
    let target = find(store, &format!("{namespace}/{name}"))
        .or_else(|_| find(store, name))
        .map_err(|_| {
            Error::Invalid(format!(
                "--net container:{name}: no container '{name}' — it must already exist and be running"
            ))
        })?;
    if !target.is_live() {
        return Err(Error::Invalid(format!(
            "--net container:{name}: '{name}' is not running — start it first (its network \
             namespace only exists while it runs)"
        )));
    }
    Ok(target)
}

/// Which netns a `--net container:<name>` join enters, or the refusal for a
/// target whose netns cannot be shared by name.
fn net_join_netns(target: &Container) -> Result<NetJoin> {
    // On a custom network the target has a NAMED netns (`sanitize(id)`), the very
    // one the pod/custom re-exec enters — reuse it and the target's SDN address.
    if target.network.is_some() {
        return Ok(NetJoin::Named {
            netns: target.id.clone(),
            ip: target.ip.clone().unwrap_or_default(),
        });
    }
    // A pod member's netns is the pod's, shared with its peers through the pod's
    // own holder bookkeeping — join the pod, not one of its members.
    if let Some(pod) = &target.pod {
        return Err(Error::Invalid(format!(
            "--net container:{} shares a pod member's netns — run this container in pod '{pod}' \
             instead (the netns is the pod's, shared with its peers)",
            target.name
        )));
    }
    // `--net none`: an isolated netns with nothing to share.
    if target.net_mode.as_deref() == Some("none") {
        return Err(Error::Invalid(format!(
            "--net container:{} has an isolated netns (`--net none`) — there is nothing to share",
            target.name
        )));
    }
    // A `-p` container owns an ANONYMOUS netns (its own slirp, never `ip netns
    // add`ed), which the holder-based `ip netns exec` cannot enter. Honest
    // boundary: put the target on a `delonix network` to share its netns by name.
    if !target.ports.is_empty() {
        return Err(Error::Invalid(format!(
            "--net container:{0} has its own slirp netns (it published ports with -p) — put '{0}' \
             on a `delonix network create`d network to share its netns by name",
            target.name
        )));
    }
    // The host netns only when the target IS in it, measured rather than read off
    // the record (#1082). Since 0.2.0 the default network is `private` — the
    // container's own netns with its own slirp — and this branch, written when the
    // default was the host, handed an ordinary container's joiner every interface
    // of the host: `--net host` without asking for it. An anonymous netns cannot
    // be entered by name, so the join is refused with the way out instead.
    match target.pid.map(shares_our_netns) {
        Some(Some(true)) => Ok(NetJoin::Host),
        _ => Err(Error::Invalid(format!(
            "--net container:{0} has a network namespace of its own (the default `private` \
             network) that cannot be joined by name — put '{0}' on a `delonix network create`d \
             network to share its netns, or run it with `--net host` if the host's network is \
             what you want",
            target.name
        ))),
    }
}

/// Whether process `pid` is in the network namespace this process is in:
/// `Some(true)`/`Some(false)` when both links are readable, `None` when either is
/// not (a dead pid, a namespace we may not read) — and `None` never joins the
/// host.
fn shares_our_netns(pid: i32) -> Option<bool> {
    let theirs = std::fs::read_link(format!("/proc/{pid}/ns/net")).ok()?;
    let ours = std::fs::read_link("/proc/self/ns/net").ok()?;
    Some(theirs == ours)
}

/// Names the descriptor the second pass inherits its container's name claim on.
const CLAIM_FD_ENV: &str = "DELONIX_REEXEC_CLAIM_FD";

/// The name claim the first pass shared with this one, if it did.
fn inherited_name_claim() -> Option<delonix_state::NameClaim> {
    let fd = std::env::var(CLAIM_FD_ENV).ok()?.parse().ok()?;
    delonix_state::NameClaim::inherited(fd)
}

fn reexec_into_netns(
    id: &str,
    netns: &str,
    ip: &str,
    opts: &RunOpts,
    detach_on_fail: bool,
    claim: Option<&delonix_state::NameClaim>,
) -> Result<()> {
    // Enters the netns `netns` (the container's in `--net <custom>`, where
    // `netns == sanitize(id)`; the shared POD's in `--pod`, where it differs from `id`).
    // The actionable "pod does not exist" message lives at the `--pod` call
    // site in `cmd_run` (it can tell an absent pod from a real fault by its
    // member count); here the generic infra message is correct.
    let prefix = infra::join_argv(netns).ok_or_else(|| Error::Runtime {
        context: "join_argv",
        message: super::po::t("ingress infra is down — no holder to enter").into(),
    })?;
    let exe = delonix_node::own_exe().map_err(|e| Error::Runtime {
        context: "current_exe",
        message: e.to_string(),
    })?;
    // The spec goes by FILE, not by `std::env::args()`. Re-executing the original
    // arguments seemed simpler and was WRONG: `cmd_run` is also called as a
    // library (kind mode starts nodes this way), and there the process args are
    // `cluster create ...` — the re-exec ran the WHOLE `cluster create` again
    // inside the netns, recursively. An explicit internal form doesn't depend on
    // who called it.
    let spec_path = super::util::state_root().join(format!(".reexec-{id}.json"));
    // A relative bind source (`./addons:/mnt/extra-addons`) is resolved against
    // the CWD, and the 2nd pass does not run in the caller's CWD: every relative
    // bind on a custom network or pod failed with `no such bind path ./addons`.
    // Measured with the `odoo` template's dev manifest, whose two bind mounts are
    // the whole point of it. Anchored here, where the CWD is still the caller's.
    let mut anchored = opts.clone();
    if let Ok(cwd) = std::env::current_dir() {
        anchored.volumes = anchor_relative_binds(&opts.volumes, &cwd);
    }
    let json = serde_json::to_string(&anchored).map_err(|e| Error::Invalid(e.to_string()))?;
    // BUG FOUND: `std::fs::write` creates the file at the ambient umask
    // (typically 0644, world-readable). `opts.env` carries the raw `-e
    // KEY=VALUE` pairs the user passed — commonly credentials — and for a
    // FOREGROUND container this file sits on disk for the container's whole
    // lifetime (the spawned child blocks until the container exits). Fixed
    // with the same `create_new` (O_EXCL, no symlink-follow) + 0600 pattern
    // already used for the libvirt network XML temp file.
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = std::fs::remove_file(&spec_path); // leftover OF OURS from a crashed previous run
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&spec_path)?;
        f.write_all(json.as_bytes())?;
    }
    let mut cmd = std::process::Command::new(&prefix[0]);
    cmd.args(&prefix[1..])
        .arg(&exe)
        .args(["netns", "run"])
        .arg(&spec_path)
        .envs(reexec_env(id, ip));
    if let Some(claim) = claim {
        let fd = claim.share_with(&mut cmd);
        cmd.env(CLAIM_FD_ENV, fd.to_string());
    }
    // `nsenter` and `ip netns exec` both `exec`, so this child IS the second pass,
    // which relays to the container in its turn.
    let status = cmd.spawn().and_then(|mut child| {
        let _relay = runtime::sigproxy::Relay::to(child.id() as i32, false);
        child.wait()
    });
    let _ = std::fs::remove_file(&spec_path);
    let status = status.map_err(|e| Error::Runtime {
        context: "re-exec nsenter",
        message: e.to_string(),
    })?;
    if !status.success() {
        // Only detach if THIS container owns the netns (`--net <custom>`); in a pod the
        // netns belongs to the sandbox and is shared — detaching it would take down the peers.
        if detach_on_fail {
            let record = stored_record(id);
            match live_owner(&record) {
                None => infra::detach_container(id, ip),
                Some(c) => warn_attach_kept(c, ip),
            }
        }
        // For a FOREGROUND run the 2nd pass IS the container's parent, so the code
        // it exits with is the CONTAINER's own code (see `propagate_exit_status`,
        // which the inner `cmd_run` calls). Flattening that into a generic error
        // meant `run --net <net> sh -c "exit 42"` came back as 1 — better than the
        // 0 it used to be before exit codes propagated at all, but still not the
        // number the workload chose, so a job runner on a custom network still
        // could not tell one failure from another. Detached runs keep the old
        // message: there the child only ever reports whether the START worked.
        if !opts.detach {
            propagate_exit_status(&Status::Failed(status.code().unwrap_or(1)));
        }
        // Name the network the user wrote (`--net myodoo-net`), not the netns id
        // (a hash that appears nowhere in their manifest), and hand back the
        // class the inner pass already decided.
        let label = if opts.net.is_empty() || opts.pod.is_some() {
            netns
        } else {
            opts.net.as_str()
        };
        return Err(netns_start_error(label, status.code()));
    }
    Ok(())
}

/// The record of container `id` as the store has it now, if it can be read.
/// One start of a container at a time on the custom-network path (#798). The
/// file lives in the container's own directory, which `rm` removes with it.
struct StartLock(std::fs::File);

impl StartLock {
    fn acquire(id: &str) -> Result<StartLock> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let dir = super::util::state_root().join("containers").join(id);
        std::fs::create_dir_all(&dir).map_err(|e| Error::Invalid(format!("start lock: {e}")))?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join("start.lock"))
            .map_err(|e| Error::Invalid(format!("start lock: {e}")))?;
        // Bounded exclusive lock (shared `delonix_host::flock_exclusive`): a
        // stuck holder refuses at the deadline rather than hanging the start.
        if !delonix_host::flock_exclusive(f.as_raw_fd()).unwrap_or(false) {
            return Err(Error::Invalid(format!(
                "{id}: could not lock its start within the deadline"
            )));
        }
        Ok(StartLock(f))
    }
}

impl Drop for StartLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: fd still open; we own the File until here.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn stored_record(id: &str) -> Option<Container> {
    Store::open(super::util::state_root().join("containers"))
        .ok()?
        .load(id)
        .ok()
}

/// PURE. The live container that forbids undoing a `--net <custom>` attach
/// after the 2nd pass reported a failed start, or `None` when undoing is safe.
///
/// The 2nd pass's exit status says that ONE start attempt failed. It does not
/// say that nothing of this container is running, and «live» is the `is_live`
/// test every signal in this engine goes through (pid + start time). Measured
/// (#798, v5.0.2, a 3-node kind cluster): a start reported «init exited with
/// code 126», the 1st pass undid the attach — veth, ref marker and IPAM lease —
/// and the container's `/sbin/init` kept running under its supervisor. It stayed
/// `Up` with only `lo`, and its address was free for the next attach on the
/// network. Keeping the network of a live process is the reversible choice; the
/// failure is still returned.
fn live_owner(record: &Option<Container>) -> Option<&Container> {
    record.as_ref().filter(|c| c.is_live())
}

/// Says why the network of `c` stayed after a start that reported a failure.
fn warn_attach_kept(c: &Container, ip: &str) {
    output::warn(&super::po::tf(
        "{name}: the start reported a failure, but its process {pid} is running — its network \
         ({ip}) is kept instead of undone. Check it with `delonix container describe {name}`, \
         and remove it with `delonix container rm -f {name}` if it should not be running",
        &[
            ("name", c.name.as_str()),
            ("pid", &c.pid.map(|p| p.to_string()).unwrap_or_default()),
            ("ip", ip),
        ],
    ));
}

/// Makes every relative bind source (`./x`, `../x`, `.`) absolute against
/// `cwd`, leaving named volumes and absolute paths untouched. The same test
/// `VolumeStore::resolve_spec` uses to tell a bind from a named volume: the
/// source starts with `.` or `/`.
fn anchor_relative_binds(specs: &[String], cwd: &std::path::Path) -> Vec<String> {
    specs
        .iter()
        .map(|spec| match spec.split_once(':') {
            Some((src, rest)) if src.starts_with('.') => {
                format!("{}:{rest}", cwd.join(src).display())
            }
            _ => spec.clone(),
        })
        .collect()
}

/// The error of a `--net <custom>`/`--pod` start whose 2nd pass failed.
///
/// The 2nd pass is a separate process: it has already printed the real reason
/// on stderr and exited with that reason's class (69 for a capability this host
/// lacks, 4 for something missing…). This used to be one `Invalid` for every
/// case, so the command exited 1 and the last line on screen read `(exit
/// Some(69))` — measured on the `odoo` template, whose stack stopped there while
/// the actual cause scrolled past one line above. The class maps back so a
/// reconciler reading the exit code sees what the inner pass decided.
fn netns_start_error(network: &str, code: Option<i32>) -> Error {
    use delonix_model::exitcode as x;
    let msg = super::po::tf(
        "the container did not start inside network '{network}' — the reason is on the line above (exit {code})",
        &[
            ("network", network),
            ("code", &code.map_or_else(|| "signal".to_string(), |c| c.to_string())),
        ],
    );
    match code {
        // `NotFound` prints as «no such {0}», so it gets a noun of its own.
        Some(x::NOT_FOUND) => Error::NotFound(super::po::tf(
            "resource the container needs inside network '{network}' — the reason is on the line above (exit {code})",
            &[("network", network), ("code", &x::NOT_FOUND.to_string())],
        )),
        Some(x::NOT_RUNNING) => Error::NotRunning(msg),
        Some(x::CONFLICT) => Error::Conflict(msg),
        Some(x::UNAVAILABLE) => Error::Unavailable(msg),
        Some(x::NO_PERMISSION) => Error::PermissionDenied(msg),
        Some(x::TIMEOUT) => Error::Timeout(msg),
        _ => Error::Invalid(msg),
    }
}

/// The 2nd re-exec pass (`delonix netns run <spec.json>`, hidden — not a public
/// subcommand). Runs ALREADY inside the holder's userns+netns.
pub(crate) fn run_from_spec(path: &std::path::Path) -> Result<()> {
    let json = std::fs::read_to_string(path)?;
    let opts: RunOpts = serde_json::from_str(&json).map_err(|e| Error::Invalid(e.to_string()))?;
    let (images, store) = open_stores()?;
    cmd_run(&images, &store, opts)
}

/// The warm-plane's SECOND pass, run IN-PROCESS by a pooled runner already parked
/// inside the holder (ADR-0095, `delonix-warm`). The cold custom-network path
/// re-execs a fresh `nsenter … ip netns exec <netns> -- delonix netns run <spec>`
/// child and re-pays the whole binary load + store open + image resolve — the
/// +322 ms the isolated profile measured. The warm path pays none of it: the host
/// side has already run `attach_container` (veth wired, IP leased, the named netns
/// created), the runner is already resident inside the holder's userns+mountns
/// (its `nsenter` launch prefix), and here we only
///   1. `setns` into the holder-built `/run/netns/<netns>` (visible and enterable
///      from inside the holder's userns+mountns),
///   2. announce the id+IP through the SAME `DELONIX_REEXEC_*` env the cold
///      re-exec sets, and
///   3. call [`cmd_run`] with the runner's RESIDENT stores — its `reexec == true`
///      branch then skips the attach and the re-exec and launches straight into
///      this netns.
///
/// `/sys` staleness in THIS process is irrelevant: the container child clones a
/// fresh mount namespace and mounts its own `/sys`/`/proc`/`/dev` after it is in
/// the netns (the `mounts` spawn phase), exactly as the cold 2nd pass does.
///
/// Called only from `__poolrunner` on an isolated request, before any thread is
/// spawned, so `setns` and the later `fork` both act on a single-threaded process.
pub(crate) fn run_spec_resident_isolated(
    images: &ImageStore,
    store: &Store,
    spec: &std::path::Path,
    id: &str,
    netns: &str,
    ip: &str,
) -> Result<()> {
    enter_named_netns(netns)?;
    // The same two variables the cold re-exec carries (`reexec_env`): the id
    // becomes the record's id and flips `cmd_run` onto its second-pass branch;
    // the IP is what that branch reads instead of re-attaching.
    std::env::set_var("DELONIX_REEXEC_ID", id);
    std::env::set_var("DELONIX_REEXEC_IP", ip);
    let data = std::fs::read(spec)?;
    let opts: RunOpts = serde_json::from_slice(&data).map_err(|e| Error::Invalid(e.to_string()))?;
    cmd_run(images, store, opts)
}

/// `setns(2)` this (single-threaded) process into the holder's named netns at
/// `/run/netns/<netns>`. The caller is already in the holder's userns (so it has
/// the capability over a netns that userns owns) and mountns (so the path
/// resolves to the holder's `/run` tmpfs where `ip netns add` pinned it).
fn enter_named_netns(netns: &str) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    let path = format!("/run/netns/{netns}");
    let f = std::fs::File::open(&path).map_err(|e| Error::Runtime {
        context: "open netns",
        message: format!("{path}: {e}"),
    })?;
    // SAFETY: `f` is an open fd to a netns file we own; `setns` reads only the fd
    // and the namespace-type flag, and the process is single-threaded here.
    if unsafe { libc::setns(f.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        return Err(Error::Runtime {
            context: "setns netns",
            message: std::io::Error::last_os_error().to_string(),
        });
    }
    Ok(())
}

/// EVERY IP a container holds on the SDN: the primary first, then one per additional
/// network (multi-homing). This is what the firewall has to be keyed on — keying it on
/// `c.ip` alone left every extra network ungoverned, so `ingress policy deny` blocked the
/// primary address while the container answered normally on the second one.
pub(crate) fn container_ips(c: &Container) -> Vec<String> {
    let mut ips: Vec<String> = c.ip.iter().filter(|s| !s.is_empty()).cloned().collect();
    ips.extend(
        c.extra_networks
            .iter()
            .map(|e| e.ip.clone())
            .filter(|s| !s.is_empty()),
    );
    ips
}

/// Applies `fw` over ALL of the container's IPs (see [`container_ips`]).
/// The firewall a container on the SDN must be running under, or `None` when it
/// legitimately has none (the `default` namespace with no rules is the open SDN).
///
/// The persisted record is not enough on its own: a container outside `default`
/// whose record lost its firewall — the `ingress rm`/`clear` path did exactly that
/// until NaaS audit P0-4 — would otherwise be started with NO chain, i.e. reachable
/// from every namespace. Its namespace alone is a firewall to enforce.
pub(crate) fn firewall_to_enforce(c: &Container) -> Option<delonix_model::records::ContainerFw> {
    match &c.firewall {
        Some(fw) if fw.enabled => Some(delonix_model::records::ContainerFw {
            // The container's namespace, never the record's: a record written
            // before `firewall_or_new` existed can carry `default` for a `teamA`
            // container, and enforcing it as written inverts the isolation
            // (accept `default`, drop `teamA`) — NaaS S1 review, A4.
            namespace: c.namespace.clone(),
            ..fw.clone()
        }),
        _ if c.namespace != "default" => Some(delonix_model::records::ContainerFw {
            enabled: true,
            namespace: c.namespace.clone(),
            ..Default::default()
        }),
        _ => None,
    }
}

/// The container's firewall record to EDIT: the persisted one, or a fresh one that
/// already carries the container's namespace.
///
/// `unwrap_or_default()` gave a fresh record the namespace `default`, whatever the
/// container's was. On a `teamA` container with no record (the state `ingress
/// rm`/`clear` used to leave it in), the next `egress deny` then built a chain that
/// accepted the `default` namespace and dropped `teamA` — the isolation inverted,
/// with nothing reporting it.
/// Annotation on a container that is closed until its policy is applied.
pub(crate) const POLICY_HOLD_ANNOTATION: &str = "delonix.io/policy-hold";

/// The closed state: default-deny both ways, no rules. Written with the policy
/// fields the dataplane has always understood, so a holder from before this
/// change enforces it too instead of ignoring an unknown field.
pub(crate) fn policy_hold_firewall(namespace: &str) -> delonix_model::records::ContainerFw {
    delonix_model::records::ContainerFw {
        enabled: true,
        policy_in: "deny".to_string(),
        policy_out: "deny".to_string(),
        rules: Vec::new(),
        namespace: namespace.to_string(),
    }
}

pub(crate) fn firewall_or_new(c: &Container) -> delonix_model::records::ContainerFw {
    let mut fw = c.firewall.clone().unwrap_or_default();
    // Also for an EXISTING record: one written with the wrong namespace is
    // corrected on its next edit instead of being written back as it was (A4).
    fw.namespace = c.namespace.clone();
    fw
}

pub(crate) fn apply_firewall_everywhere(
    c: &Container,
    fw: &delonix_model::records::ContainerFw,
) -> Result<()> {
    let ips = container_ips(c);
    let refs: Vec<&str> = ips.iter().map(|s| s.as_str()).collect();
    // While a container is held, whatever the policy documents write goes to its
    // RECORD (the intended state) and the dataplane keeps the closed chain: a
    // policy that has applied its default but not yet its rules must not open a
    // door the next document was going to shut. The release applies the record.
    if c.annotations.contains_key(POLICY_HOLD_ANNOTATION) {
        return infra::apply_firewall_all(&c.id, &refs, &policy_hold_firewall(&c.namespace))
            .map_err(Into::into);
    }
    infra::apply_firewall_all(&c.id, &refs, fw).map_err(Into::into)
}

/// Which LIVE container is publishing this host port? `None` = free.
/// (Only live containers count: dead ones no longer hold it — and if some orphan
/// process holds it, `reap_orphan_net` clears it before this.)
///
/// The recorded status alone cannot answer that. `container kill` returns as soon
/// as the signal is delivered, and the record is reconciled only later by
/// whoever reaps the process — so for a few seconds a container that is already
/// gone is still `Running` in the store. Trusting the status there refused a
/// `run` that republished the port and named a dead container as the holder to
/// `stop`, which could not help. `is_live` puts the claim to the kernel (pid AND
/// start time, so a recycled pid cannot answer for it).
pub(crate) fn port_owner(store: &Store, host_port: &str) -> Result<Option<String>> {
    for c in store.list()? {
        if !matches!(
            c.status,
            delonix_model::records::Status::Running | delonix_model::records::Status::Paused
        ) || !c.is_live()
        {
            continue;
        }
        for p in &c.ports {
            if let Ok((hp, _, _)) = delonix_sdn::parse_publish(p) {
                if hp == host_port {
                    return Ok(Some(c.name));
                }
            }
        }
    }
    Ok(None)
}

/// Host-level "is this port already held by something delonix doesn't track"
/// check — factored out of `cmd_run`'s preflight loop so it's unit-testable on
/// its own, without spinning up a whole container. `None` = free to bind (as far
/// as a busy-port conflict goes; privilege and `port_owner` are separate checks
/// upstream of this one). Structured like the sibling errors in this preflight:
/// the fact first, then ready-to-copy ways out.
fn host_port_conflict_error(hp: &str, cp: &str, addr: Option<&str>, proto: &str) -> Option<Error> {
    let p = hp.parse::<u16>().ok()?;
    let bind = delonix_sdn::publish_bind_addr(addr);
    // Per transport, for the reason in `delonix_sdn::Proto`. An unparseable proto
    // never reaches here (the spec was validated upstream); if it ever did, the
    // check is SKIPPED rather than answered about the wrong transport.
    let transport = delonix_sdn::Proto::parse(proto).ok()?;
    if !delonix_sdn::host_port_busy(&bind, p, transport) {
        return None;
    }
    let who =
        delonix_sdn::host_port_owner_process(p).unwrap_or_else(|| "another process".to_string());
    let alt = p as u32 + 10000;
    Some(Error::Invalid(super::po::tf(
        "port {hp}/{proto} is already in use on the host by {who} — not a delonix container\n\
         \n\
         fix it with ONE of these:\n\
         \x20 delonix container run -p {alt}:{cp} ...    # publish on another port\n\
         \x20 ss -tlnp | grep :{hp}    # or find and stop whoever holds it",
        &[
            ("hp", hp),
            ("proto", proto),
            ("who", &who),
            ("alt", &alt.to_string()),
            ("cp", cp),
        ],
    )))
}

/// `container start` — restarts a stopped/crashed container with the spec stored
/// in the `Store` (command/env/mounts/network/ports) and the PERSISTENT rootfs
/// (rootless: the flat copy in `containers/<id>/rootfs`; root: remounts the
/// overlay, whose `upper` preserves the writes). It's what `rm`+`run` lacks: it
/// doesn't lose the state written inside the container.
/// `container start`. A start that FAILS after its record was removed takes
/// the container's directory with it — see [`discard_unstarted`].
///
/// `rm -f` of a container whose start is in flight purges the directory while
/// the start is still writing into it: its init creates the overlay's mount
/// points under `merged/` and its log shim opens `log`, so the purge fails with
/// `Directory not empty`, or finishes and is undone. The start then fails (its
/// rootfs is gone, or its publish is refused: the record is gone), and nothing
/// will ever find the directory again — `rm` and `prune` go through records.
/// Measured 2026-09-29, `rm -f` 5 ms after `start`: `rm` rc 0, record gone,
/// `containers/<id>/{log,merged/sys,merged/proc,merged/.delonix_old}` left.
/// The start is the last writer, so the start cleans; only on the host's pass,
/// where `rm` itself would have run.
pub(crate) fn cmd_start(images: &ImageStore, store: &Store, id: &str) -> Result<()> {
    let cid = find(store, id)?.id;
    let started = start_container(images, store, &cid);
    if started.is_err() && std::env::var("DELONIX_REEXEC_ID").is_err() {
        discard_unstarted(images, store, &cid);
    }
    // It is awake. After the start and not before it: a wake that failed has to find
    // the mark again, or the retry would leave this one out (ADR-0150 D3).
    if started.is_ok() {
        let _ = store.update(&cid, |cur| cur.hibernated_bytes.take().is_some());
    }
    started
}

/// The `start` VERB: an already running container is a success, as in Docker
/// and Podman (both answer 0 and touch nothing), where [`cmd_start`] answered
/// rc 1 «invalid argument». A script that runs `start` to make sure a
/// container is up read that 1 as a failure of the very thing it wanted.
///
/// Only the verb, not [`cmd_start`]: pods, compose, `cluster start`, the dash
/// and the Docker API's 304 all call it and rely on the refusal. A PAUSED
/// container is still refused — Docker refuses it too ("try unpause"), and
/// answering 0 would claim it runs. Prints the id, as a real start does, and
/// says on stderr that nothing was started.
fn start_verb(images: &ImageStore, store: &Store, id: &str) -> Result<()> {
    let mut c = find(store, id)?;
    reconcile_with_diagnostics(store, &mut c);
    if c.status == delonix_model::records::Status::Running {
        eprintln!(
            "{}",
            super::po::tf(
                "{name} is already running: nothing to start",
                &[("name", &c.name)]
            )
        );
        println!("{}", c.id);
        return Ok(());
    }
    cmd_start(images, store, id)
}

/// Whether `id` is already in the state [`start_container`] refuses to act on,
/// reconciled first — the record's own `status` is stale until it is.
///
/// Lives next to that refusal on purpose, reading the same two variants, so the
/// two cannot drift apart. `cluster start` asks this before each node (#807):
/// refusing is right for ONE container and wrong as a reason to leave the rest
/// of a cluster stopped, and a caller that wants to skip must not have to match
/// on the text of an error message to know what it is skipping.
pub(crate) fn already_running(store: &Store, id: &str) -> Result<bool> {
    let mut c = find(store, id)?;
    reconcile_with_diagnostics(store, &mut c);
    Ok(matches!(
        c.status,
        delonix_model::records::Status::Running | delonix_model::records::Status::Paused
    ))
}

/// The detail of the `start` event of a container that had never run.
const FIRST_START: &str = "first start";

/// How a caller wants a start wired, when it is not the plain detached one.
///
/// Internal: the Docker API sets it on the `container start` it re-executes
/// (`cmd::dockerio`). An environment variable, like `DELONIX_REEXEC_ID`, because
/// it has to reach the second pass of a start on a custom network, which is
/// another process. The container never sees it: `apply_env` starts from nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StartIo {
    /// In the foreground, on this process's stdio, exiting with the container's
    /// own code.
    pub attached: bool,
    pub tty: bool,
    pub stdin: bool,
    /// Remove the container once it exits.
    pub rm: bool,
}

impl StartIo {
    pub(crate) const ENV: &'static str = "DELONIX_START_IO";

    pub(crate) fn to_env(self) -> String {
        [
            (self.attached, "attached"),
            (self.tty, "tty"),
            (self.stdin, "stdin"),
            (self.rm, "rm"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(",")
    }

    fn parse(s: &str) -> Self {
        let has = |name: &str| s.split(',').any(|p| p == name);
        StartIo {
            attached: has("attached"),
            tty: has("tty"),
            stdin: has("stdin"),
            rm: has("rm"),
        }
    }

    fn from_env() -> Self {
        std::env::var(Self::ENV)
            .map(|s| Self::parse(&s))
            .unwrap_or_default()
    }
}

fn start_container(images: &ImageStore, store: &Store, id: &str) -> Result<()> {
    let io = StartIo::from_env();
    let mut c = find(store, id)?;
    reconcile_with_diagnostics(store, &mut c);
    let first = (c.status == Status::Created).then_some(FIRST_START);
    if matches!(
        c.status,
        delonix_model::records::Status::Running | delonix_model::records::Status::Paused
    ) {
        return Err(Error::Invalid(format!("{} is already running", c.name)));
    }
    // `start` reasserts the desired state = running (clears the user's `stop`).
    //
    // AFTER the refusal above, not before it: a `start` that starts nothing
    // must not withdraw what a `stop` or an `rm -f` asked for. A process still
    // exiting past their wait (DX-8101) is exactly a container that reads
    // `Running` here, and clearing the mark on the way to «already running» let
    // its supervisor restart it once the exit came.
    let _ = store.update(&c.id, |cur| {
        cur.stopped_by_user = false;
        super::kindmode::lift_unapplied_node_limits(cur);
        true
    });
    c.stopped_by_user = false;
    super::kindmode::lift_unapplied_node_limits(&mut c);

    // A FinOps claim from the PREVIOUS incarnation describes a cgroup that no
    // longer exists (ADR-0129 D4). Dropped here, before the launch and whatever
    // its outcome: the new cgroup carries the kernel's defaults, so there is
    // nothing to restore, and a claim left behind would make the next reclaim
    // pass believe this workload is already held.
    delonix_linux::finops_reclaim::forget_one(&super::util::state_root(), &c.id);

    // And so does a HEALTH reading from that incarnation, for the same reason:
    // it describes a process that no longer exists. Measured (ADR-0129 F5a):
    // `container activate` on a stopped workload returned 0 in 0.09s with
    // nothing listening, because `wait_until_healthy` read the `healthy` the
    // monitor had written BEFORE the stop — the one thing that verb exists to
    // prevent, since whatever called it splices a client onto the backend the
    // moment it returns. Cleared here rather than in the wait so that
    // `container ps` stops saying `(healthy)` about a service that has not come
    // up either; the monitor rewrites it at its first probe after the launch.
    let _ = store.update(&c.id, |cur| {
        cur.health_state = None;
        true
    });
    c.health_state = None;

    // Custom network: the SAME two-pass re-exec as `cmd_run` (see
    // `reexec_into_netns`). It was forgotten on the old `join_netns` path — which
    // never worked in rootless — and a `start` of a container with a network blew
    // up with `clone failed: EPERM`. Fixing only `run` wasn't enough: `start`
    // creates the container just like `run`, and has exactly the same namespace
    // problem.
    let reexec = std::env::var("DELONIX_REEXEC_ID").is_ok();
    if let Some(n) = c.network.clone() {
        if !reexec {
            // Two concurrent starts of one container both pass the check above, and
            // each one's attach and failure path then act on the other's network:
            // measured (#798), the start that lost left the one that won running with
            // no `eth0`. Held until the second pass returns, so the next start sees
            // `Running` and is refused before it attaches anything. Only this branch:
            // the second pass is exec'd (the descriptor is close-on-exec), whereas the
            // host-network path forks a supervisor that would inherit the lock.
            let _start = StartLock::acquire(&c.id)?;
            let mut now = find(store, &c.id)?;
            reconcile_with_diagnostics(store, &mut now);
            if matches!(
                now.status,
                delonix_model::records::Status::Running | delonix_model::records::Status::Paused
            ) {
                return Err(Error::Invalid(format!("{} is already running", c.name)));
            }
            let (netns, ip) = infra::attach_container(&c.id, &n, &c.namespace)?;
            // The attach re-pins the port to its own address only; the prefixes
            // the engine authorised (a Kind node's PodCIDR) come back from the
            // record, or a restarted node would drop every pod packet it routes.
            if let Err(e) =
                apply_source_overrides(&c.id, &c.name, &c.allowed_sources, c.source_check_disabled)
            {
                infra::detach_container(&c.id, &ip);
                return Err(e);
            }
            if let Err(e) = refuse_if_namespace_isolation_inert(&c.namespace) {
                infra::detach_container(&c.id, &ip);
                return Err(e);
            }
            // Re-register in the L7 proxy (`--expose`) HERE, on the host — the spawn via
            // nsenter doesn't run from the reexec'd process.
            if let Some(port) = c.expose {
                let _ = super::ingress_proxy::auto_register(&c.name, &c.namespace, &ip, port);
            }
            return reexec_start(&c.id, &netns, &n, &ip, true);
        }
        c.ip = std::env::var("DELONIX_REEXEC_IP").ok();
        if let Some(ip) = c.ip.clone() {
            for spec in &c.ports {
                if let Err(e) = infra::publish_port(&ip, spec) {
                    // Custom network: cleanup in the ingress, no own slirp. A
                    // `start` that fails keeps the container's leases — it still
                    // exists, and its next `start` must come back on them.
                    stop_ports(&c, None);
                    infra::detach_container_keep_lease(&c.id, &ip);
                    return Err(e.into());
                }
            }
            // Re-attach the ADDITIONAL networks. The record kept them across the stop,
            // but nothing ever replayed them: a multi-homed container came back with
            // `eth1` simply gone while `describe` still listed the network — a service
            // reachable only over that second network broke on the first restart, in
            // silence. The IP is re-requested from IPAM under the same container id, so
            // it normally comes back identical; if it differs, the record is corrected
            // rather than left pointing at an address that no longer exists.
            let extras = c.extra_networks.clone();
            for en in &extras {
                match infra::attach_extra_container(&c.id, en.idx, &en.network, &c.namespace) {
                    Ok((_ifname, new_ip)) if new_ip != en.ip => {
                        let (net, ip2) = (en.network.clone(), new_ip.clone());
                        if let Some(slot) = c
                            .extra_networks
                            .iter_mut()
                            .find(|x| x.network == en.network)
                        {
                            slot.ip = new_ip;
                        }
                        let _ = store.update(&c.id, |cur| {
                            match cur.extra_networks.iter_mut().find(|x| x.network == net) {
                                Some(s) => {
                                    s.ip = ip2.clone();
                                    true
                                }
                                None => false,
                            }
                        });
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!(
                        "{}",
                        super::po::tf(
                            "warning: network '{net}' of '{name}' not reattached on start: {e}",
                            &[
                                ("net", &en.network),
                                ("name", &c.name),
                                ("e", &e.to_string()),
                            ],
                        )
                    ),
                }
            }
            // Re-applies the persisted firewall (namespace isolation, Dependency,
            // Ingress) — the nft chain lives in the holder's EPHEMERAL netns, so a
            // restarted container would lose the isolation without this. Keyed on
            // EVERY IP (primary + extras), otherwise the additional networks come
            // back ungoverned.
            //
            // A REFUSAL TO START, not a warning (NaaS audit P0-3): a container that
            // comes back without its chain answers every namespace and every source
            // its rules were written to stop, while `inspect` still shows them. The
            // attach is undone the same way a refused publish undoes it above.
            if let Some(fw) = firewall_to_enforce(&c) {
                if let Err(e) = apply_firewall_everywhere(&c, &fw) {
                    unpublish_ports(&c, None);
                    infra::detach_container(&c.id, &ip);
                    return Err(Error::Runtime {
                        context: "start",
                        message: format!(
                            "firewall/isolation of '{}' could not be reapplied, so it was not \
                             started: {e}",
                            c.name
                        ),
                    });
                }
            }
        }
    }

    // POD MEMBER: re-enter the pod's SHARED netns, the same two-pass re-exec the
    // custom-network branch above uses — but pointed at the pod's netns instead of
    // one named after this container.
    //
    // Two cases, and telling them apart is what makes this safe:
    //
    //   * the holder still serves the pod's netns (a peer is alive, or this is a
    //     lone member being restarted) — re-enter it and touch nothing else.
    //     Re-attaching here would DESTROY the netns and take the peers' network
    //     with it, which is the failure this guard exists to prevent;
    //   * the holder came back and the netns died with the old one — recreate it,
    //     with the member's own namespace so the isolation comes back with it.
    //
    // Before this, a pod member had no path back at all: `restart` rebuilt a spec
    // that could not work and died with `clone failed: EPERM`, leaving it `Dead`.
    if let Some(pn) = c.pod.clone() {
        if !reexec {
            // With NO holder at all (a reboot, a teardown) `holder_serves_netns` cannot
            // ask and answers «served», so it is asked apart: a pod that sleeps
            // through a reboot is woken by exactly this start.
            if infra::join_argv(&pn).is_none() || !infra::holder_serves_netns(&pn) {
                let (_, ip) = infra::attach_container(&pn, "ingress", &c.namespace)?;
                super::pod::apply_pod_namespace_isolation(&pn, &ip, &c.namespace)?;
            }
            let ip = infra::container_ip(&pn);
            return reexec_start(&c.id, &pn, &pn, &ip, false);
        }
        // Deliberately NOT setting `c.ip` here: `cmd_run` leaves a pod member's
        // record without one (the address belongs to the pod's netns, not to the
        // member), and a restarted member reporting an IP that a freshly-run one
        // does not would be a new inconsistency, not a fix.
        //
        // Its ports go back on the ingress, as `run` publishes them. `stop` releases
        // them (a member's hostfwd lives on the shared ingress), so a `start` that
        // did not republish left the port answering nothing — measured: 200 before
        // the stop, 000 after the start.
        if let Ok(ip) = std::env::var("DELONIX_REEXEC_IP") {
            for spec in &c.ports {
                if let Err(e) = publish_with_retry(&ip, spec) {
                    stop_ports(&c, None);
                    return Err(e);
                }
            }
        }
    }

    let rootfs = if runtime::is_rootless() {
        // A container created before the layers were shared still carries a full
        // private copy of the image. This is the ONE moment it can be converted:
        // the tree is nobody's while the container is down, and a running one
        // cannot be converted at all (its process is pivot_root'ed into it).
        // Best-effort by construction — see `migrate_flat_to_overlay`; a start
        // never fails because of it.
        super::util::migrate_flat_to_overlay(images, &c.id, &c.image);
        // Overlay (`merged/`, remounted by the container's own init) or the
        // legacy flat copy — `existing_rootfs_path` knows which this container is.
        let rfs = images.existing_rootfs_path(&c.id).ok_or_else(|| {
            Error::Invalid(format!(
                "rootfs of {} no longer exists — use `run` again",
                c.name
            ))
        })?;
        rfs.to_string_lossy().into_owned()
    } else {
        // The layers it was created on, not whatever the tag names today.
        let mounted = match images.remount_recorded_rootfs(&c.id) {
            Some(m) => m?,
            None => {
                let img = resolve_or_pull(images, &c.image)?;
                images.mount_rootfs(&img, &c.id)?
            }
        };
        mounted.to_string_lossy().into_owned()
    };

    // The same launch and the same spawn specification as `run` — one builder.
    // Two literals of `RunSpec` diverged SIX times (`-v`, `-p` on a custom network,
    // extra networks, pod membership, DNS, confinement), and a seventh was found
    // while unifying them: `start` ignored `--net none` (a container created with
    // no network came back with the HOST's, measured: 1 interface after `run`, 27
    // after `stop`+`start`) and `--log-file` (the new output went to the default
    // log while the record pointed at the requested one).
    let default_log = images
        .root()
        .join("containers")
        .join(&c.id)
        .join("log")
        .to_string_lossy()
        .into_owned();
    // Reconstruct the ROOTFUL default uplink from the record, the privileged twin
    // of `rootless_uplink` below: a `--net private` container started with real
    // privilege comes back on its own netns + veth bridge. The bridge address is
    // the one leased at `run` and persisted as `c.ip`; a record from before this
    // field (no `c.ip`) gets the same deterministic lease back.
    let rootful_uplink = !reexec
        && c.net_mode.as_deref() == Some("private")
        && c.network.is_none()
        && c.pod.is_none()
        && !runtime::is_rootless();
    let uplink_ip = if rootful_uplink {
        c.ip.clone()
            .or_else(|| delonix_sdn::ipam::allocate(delonix_sdn::uplink::UPLINK_PREFIX, &c.id).ok())
    } else {
        None
    };
    let launch = delonix_compute::launch::Launch {
        slirp_ports: delonix_compute::launch::slirp_ports(
            c.network.is_some(),
            c.pod.is_some(),
            &c.ports,
        ),
        // Reconstruct the default rootless uplink from the record: a container
        // created with `--net private` (the default) keeps its own netns + slirp
        // across `start`. Records predating this field (net_mode None/"host") stay
        // on the host netns, as they were created.
        rootless_uplink: !reexec
            && c.net_mode.as_deref() == Some("private")
            && c.network.is_none()
            && c.pod.is_none()
            && runtime::is_rootless(),
        rootful_uplink,
        uplink_ip,
        rootfs,
        mounts: c.mounts.clone(),
        // Detached under a supervisor, unless the caller is the operator's end.
        detach: !io.attached,
        tty: io.attached && io.tty,
        stdin_open: io.attached && io.stdin,
        second_pass: reexec,
        net_none: c.net_mode.as_deref() == Some("none"),
        custom_net: c.network.clone(),
        pod: c.pod.is_some(),
        attached_ip: c.ip.clone(),
        pod_infra_pid: None,
        pod_shared_pid: false,
        pod_pidns_pid: None,
        apparmor: c.apparmor.clone(),
        log_path: Some(c.log_path.clone().unwrap_or(default_log)),
        // `start` brings back a container whose record exists: an `rm -f` while
        // it starts must not see it recreated (see `publish_incarnation`).
        replaces_record: true,
        auto_remove: io.rm,
    };
    if io.attached {
        return start_attached(images, store, &mut c, &launch, first);
    }
    let policy = c.restart_policy.clone().unwrap_or_default();
    if should_supervise(&policy, true, true) {
        delonix_node::events::emit(
            &super::util::state_root(),
            "container",
            "start",
            &c.id,
            &c.name,
            first,
        );
        return with_host_workload(images, store, |w| {
            delonix_compute::launch::WorkloadRuntime::supervise(w, &mut c, &launch, &policy)
        });
    }
    with_host_workload(images, store, |w| {
        delonix_compute::launch::WorkloadRuntime::create(w, &mut c, &launch)
    })?;
    delonix_node::events::emit(
        &super::util::state_root(),
        "container",
        "start",
        &c.id,
        &c.name,
        first,
    );
    println!("{}", c.id);
    Ok(())
}

/// A start in the foreground ([`StartIo::attached`]): returns once the container
/// has exited, and makes this process exit with its code.
///
/// The `die` event is what tells the caller that the container RAN: a start that
/// was refused exits non-zero too, and leaves none. It is written before `--rm`
/// removes the record, because `wait` then has nowhere else to read the code.
fn start_attached(
    images: &ImageStore,
    store: &Store,
    c: &mut Container,
    launch: &delonix_compute::launch::Launch,
    first: Option<&str>,
) -> Result<()> {
    let root = super::util::state_root();
    delonix_node::events::emit(&root, "container", "start", &c.id, &c.name, first);
    let status = with_host_workload(images, store, |w| {
        delonix_compute::launch::WorkloadRuntime::create(w, c, launch)
    })?;
    delonix_node::events::emit(
        &root,
        "container",
        "die",
        &c.id,
        &c.name,
        Some(&format!("exit={}", status.exit_code())),
    );
    if launch.auto_remove {
        let c = find(store, &c.id)?;
        destroy_container(images, store, &c, c.pid, true)?;
    }
    propagate_exit_status(&status);
    Ok(())
}

/// Env every re-exec pass needs. The 2nd pass runs inside the holder's userns with
/// our uid mapped to **0**, so ANY path this binary resolves from `geteuid()` diverges
/// there and has to be pinned explicitly — `DELONIX_ROOT` (state root) and the ingress
/// sockets' runtime dir (see `infra::runtime_dir_env`, which documents the live
/// v0.34.1 regression from pinning only the first of the two). One list, used by both
/// re-exec sites, so a third one can't be added missing half of it. PURE.
fn reexec_env(id: &str, ip: &str) -> Vec<(String, std::ffi::OsString)> {
    let (rt_var, rt_dir) = infra::runtime_dir_env();
    vec![
        ("DELONIX_REEXEC_ID".into(), id.into()),
        ("DELONIX_REEXEC_IP".into(), ip.into()),
        (
            "DELONIX_ROOT".into(),
            super::util::state_root().into_os_string(),
        ),
        (rt_var.into(), rt_dir.into_os_string()),
    ]
}

/// The 1st pass of `start` with a custom network: re-executes itself inside the
/// netns (see `reexec_into_netns`, same mechanism, no spec — the container
/// already exists in the store, the id is enough).
/// `owns_netns` says whether the netns belongs to THIS container. It does for a
/// custom network (`netns == sanitize(id)`); it does not for a pod member, whose
/// netns is the pod's and is shared with its peers — tearing it down on one
/// member's failed start would take the whole pod's network with it. Same
/// contract `cmd_run`'s `--pod` branch already states.
/// `label` is what a failure names: the network the user wrote for a custom
/// network (the netns is a hash that appears in no manifest), the pod's netns
/// for a pod member.
fn reexec_start(id: &str, netns: &str, label: &str, ip: &str, owns_netns: bool) -> Result<()> {
    // BUG FIXED HERE: this used `join_argv(id)` and never read its own `netns`
    // parameter. It worked only because the sole caller passed a netns equal to
    // the id (the custom-network case), so the two were the same string. A pod
    // member is the first caller where they differ — and with the old code it
    // would have tried to enter a netns named after the container, which does not
    // exist. Same family as the dead-but-public helpers this repo has had to
    // delete twice: an argument accepted and ignored, with the defect waiting on
    // the first caller that made the difference visible.
    let prefix = infra::join_argv(netns).ok_or_else(|| Error::Runtime {
        context: "join_argv",
        message: super::po::t("ingress infra is down — no holder to enter").into(),
    })?;
    let exe = delonix_node::own_exe().map_err(|e| Error::Runtime {
        context: "current_exe",
        message: e.to_string(),
    })?;
    let root = super::util::state_root();
    let attached = StartIo::from_env().attached;
    let before = attached.then(|| super::dockerio::exits(&root, id));
    let status = std::process::Command::new(&prefix[0])
        .args(&prefix[1..])
        .arg(&exe)
        .args(["container", "start", id])
        .envs(reexec_env(id, ip))
        .status()
        .map_err(|e| Error::Runtime {
            context: "re-exec nsenter",
            message: e.to_string(),
        })?;
    // In the foreground a failure can be the container's own code: it ran.
    if before.is_some_and(|n| super::dockerio::exits(&root, id) > n) {
        if let Some(code) = status.code().filter(|c| *c != 0) {
            propagate_exit_status(&Status::Failed(code));
        }
        return Ok(());
    }
    if !status.success() {
        // Only tear down a netns we OWN. For a pod member the netns is the pod's
        // and is shared with its peers — detaching it here would take their
        // network down too, and free an IPAM lease that is still in use, over one
        // member failing to come back.
        if owns_netns {
            let record = stored_record(id);
            match live_owner(&record) {
                // The wire only: the container survives a failed start, and so
                // does its lease (see `detach_container_keep_lease`).
                None => infra::detach_container_keep_lease(id, ip),
                Some(c) => warn_attach_kept(c, ip),
            }
        }
        // Same error as a failed `run` on a custom network: the user's network
        // name and the class the inner pass decided, not a hash and `Some(1)`.
        return Err(netns_start_error(label, status.code()));
    }
    Ok(())
}

pub(crate) fn cmd_stop(store: &Store, id: &str, time: u64) -> Result<()> {
    println!("{}", stop_container(store, id, time)?);
    Ok(())
}

/// The stop itself, and the one line `container stop` prints returned instead
/// of printed.
///
/// Extracted for FinOps' hibernation (ADR-0129 F5c), which needs BOTH halves of
/// what this does and neither of the printing. It must go through this path
/// because this is where the desired state is marked — without it a
/// `--restart always` supervisor resurrects what the reclaim pass just put to
/// sleep, which is the same defect `cmd_stop`'s own comment records — and it
/// must not print, because `system finops --reclaim --apply --output json` is
/// what `finops.apply` reads back through the MCP, and a bare name on stdout
/// ahead of the document makes it stop being JSON.
pub(crate) fn stop_container(store: &Store, id: &str, time: u64) -> Result<String> {
    let mut c = find(store, id)?;
    // BEFORE stopping: mark the desired state, otherwise the `--restart always`
    // supervisor resurrects it and the user can't stop it (measured: 6
    // incarnations after a `stop`). See `Container::stopped_by_user`.
    let _ = store.update(&c.id, |cur| {
        cur.stopped_by_user = true;
        true
    });
    // The pid MUST be read before `stop`, which sets `container.pid = None`.
    let pid = c.pid;
    // Docker `--stop-signal`: the record carries which signal to send first;
    // `None` keeps SIGTERM. Parsed here (name or number) into the number
    // `stop_with_signal` converts — a bad stored value falls back to SIGTERM
    // rather than failing a stop.
    let term_signal = c.stop_signal.as_deref().and_then(|s| parse_signal(s).ok());
    // Idempotent like docker: stopping an already-stopped container succeeds
    // (it broke the natural `stop X && rm X` idiom, RC=1 for a no-op).
    let stop_result = match term_signal {
        Some(sig) => runtime::stop_with_signal(store, &mut c, time, sig),
        None => runtime::stop(store, &mut c, time),
    };
    if let Err(e) = stop_result {
        if e.is_not_running() {
            // Not running, but what it published may still be held: a container
            // that exited on its own left its slirp behind (see `stop_ports`).
            stop_ports(&c, None);
            return Ok(c.name);
        }
        // Gone while the stop waited: a `run -d --rm` supervisor removes the record
        // as the process exits. It did stop (was «no such container», exit 4).
        if !(e.is_not_found() && store.load(&c.id).is_err()) {
            // A stop that gave up on a process still exiting has ALREADY signalled
            // it: nothing is coming back through its ports. Release them now — the
            // record keeps the process (DX-8101), and by the time it exits there
            // may be no command left to do this.
            if matches!(e, runtime::Error::StillExiting(_)) {
                stop_ports(&c, pid);
            }
            return Err(e.into());
        }
    }
    // `stop_ports`, not `unpublish_ports`: a stopped container keeps its
    // addresses; `rm` frees them.
    stop_ports(&c, pid);
    delonix_node::events::emit(
        &super::util::state_root(),
        "container",
        "stop",
        &c.id,
        &c.name,
        None,
    );
    Ok(c.id)
}

/// Parses a `docker kill -s` style signal spec into a raw signal number: a
/// bare number (`9`) or a name, case-insensitive, with or without the `SIG`
/// prefix (`kill`, `KILL`, `SIGKILL` all mean the same thing). Covers the
/// standard POSIX signals a container is realistically sent — an unknown name
/// is a clear error, never a silent no-op.
pub(crate) fn parse_signal(spec: &str) -> Result<i32> {
    if let Ok(n) = spec.parse::<i32>() {
        return Ok(n);
    }
    let upper = spec.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    Ok(match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "CHLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "WINCH" => libc::SIGWINCH,
        "IO" => libc::SIGIO,
        "SYS" => libc::SIGSYS,
        _ => return Err(Error::Invalid(format!("unknown signal: '{spec}'"))),
    })
}

/// A signal whose default action does NOT end the process: a message to a
/// container that goes on running (`CHLD`, `URG`, `WINCH`), a job-control stop,
/// or a continue. Every other signal terminates by default on Linux, so a
/// `kill` carrying one may be the container's last moment.
///
/// Stated as the small closed set that does not kill, rather than a list of the
/// ones that do: the terminating set is most of the table, and a partial list
/// would silently skip the teardown for whatever it forgot.
fn signal_may_end_the_container(sig: i32) -> bool {
    !matches!(
        sig,
        libc::SIGCHLD
            | libc::SIGURG
            | libc::SIGWINCH
            | libc::SIGSTOP
            | libc::SIGTSTP
            | libc::SIGTTIN
            | libc::SIGTTOU
            | libc::SIGCONT
    )
}

/// How long `kill` waits for the signal it sent to actually end the container
/// before concluding that it survived it. A `SIGKILL` lands in under a
/// millisecond; this budget is for a `SIGTERM` an init takes a moment to
/// honour. It is only ever paid in full by a container that does NOT die —
/// an init that ignores the signal (which a namespace's pid 1 does for any
/// signal it has no handler for) costs this much before `kill` returns.
const KILL_TEARDOWN_GRACE: std::time::Duration = std::time::Duration::from_millis(1000);

/// `true` once the recorded process is no longer live, waiting up to `budget`.
/// A record that has vanished also counts: a `run -d --rm` supervisor removes it
/// as the process exits.
fn ended_within(store: &Store, id: &str, budget: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        match store.load(id) {
            Err(_) => return true,
            Ok(cur) if !cur.is_live() => return true,
            Ok(_) => {}
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

pub(crate) fn cmd_kill(store: &Store, id: &str, signal: &str) -> Result<()> {
    let sig = parse_signal(signal)?;
    let c = find(store, id)?;
    // READ THE PID FIRST: it is what names the slirp holding the published
    // ports, and the teardown that follows the death clears it from the record.
    let pid = c.pid;
    runtime::send_signal(&c, sig)?;
    delonix_node::events::emit(
        &super::util::state_root(),
        "container",
        "kill",
        &c.id,
        &c.name,
        Some(signal),
    );
    // A `kill` that ended the container must leave the ports it published FREE
    // when it returns. It did not: `kill` returned as soon as the signal was
    // delivered, and the slirp holding the socket was torn down by the
    // supervisor afterwards — measured at +292 ms, +462 ms and +654 ms on a
    // `-d --rm` container. Every `run` republishing that port in the meantime
    // was refused by `host_port_conflict_error`, which is the honest answer to a
    // port that really is still bound; the bug was that `kill` had said it was
    // done. `container stop` never had this, because it waits and then releases
    // the ports itself — this is the same two steps, for the same reason.
    if signal_may_end_the_container(sig) && ended_within(store, &c.id, KILL_TEARDOWN_GRACE) {
        stop_ports(&c, pid);
    }
    println!("{}", c.id);
    Ok(())
}

/// Blocks until the container is no longer `Running`/`Paused`, then returns its
/// exit code — same 3 values `Status::exit_code()` already models (0 = clean,
/// N = `Failed(N)`, 137 = `Crashed`, which covers both OOM and a violent signal
/// death; this engine has no captured-real-signal path, same documented
/// limitation as everywhere else `crash_reason` is used instead of a real
/// waitpid status). Extracted from `cmd_wait` so `cmd::dockerapi`'s `POST
/// /containers/{id}/wait` can reuse the exact same polling logic and get the
/// code back as a value instead of parsing it off stdout.
///
/// `gone` is asked between two looks: once true, the wait ends with an error.
pub(crate) fn wait_for_exit(store: &Store, id: &str, gone: &dyn Fn() -> bool) -> Result<i32> {
    let mut seen: Option<String> = None;
    // Short at first, so a container that ends at once is not answered half a
    // second later; a long wait settles at the old interval.
    let mut pause = std::time::Duration::from_millis(20);
    let mut unknown_since: Option<std::time::Instant> = None;
    loop {
        // A `run -d --rm` container's supervisor removes the record right after
        // recording the exit, so the next poll found nothing and `wait`
        // answered "no such container" — Docker answers the code. The code is
        // in the `die` event the supervisor wrote before the removal.
        let mut c = match (find(store, id), &seen) {
            (Ok(c), _) => c,
            (Err(e), Some(cid)) => {
                return exit_from_events(
                    &delonix_node::events::read(&super::util::state_root()),
                    cid,
                )
                .ok_or(e);
            }
            (Err(e), None) => return Err(e),
        };
        seen = Some(c.id.clone());
        reconcile_with_diagnostics(store, &mut c);
        if c.status.is_terminal() {
            // FAIL LOUD instead of fabricating a code. `Status::exit_code()`
            // maps `Crashed` to 137, which is right when a signal really did
            // kill it — but a detached container that exited on its OWN is also
            // recorded as `Crashed` (nobody was its parent to `waitpid`), and
            // returning 137 for a clean `exit 43` is a lie in the one place an
            // orchestrator trusts absolutely. `on-failure`/CI cannot tell
            // success from failure from OOM if we invent the number.
            //
            // Not at the first look, though: a process that has a parent is gone
            // a moment before that parent writes its code down, and a wait that
            // looked in between answered «not captured» for an ordinary exit.
            if exit_code_unknown(&c) {
                let since = *unknown_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() < std::time::Duration::from_secs(2) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    continue;
                }
                return Err(Error::Invalid(super::po::tf(
                    "exit code of '{name}' was not captured: this engine is not the process's \
                     parent when detached, so only THAT it died is known. To get the real code, \
                     run it in the FOREGROUND (the CLI is then the parent and exits with the \
                     container's own code), or detach it under a supervisor with `--restart \
                     on-failure` / `always` / `unless-stopped`.",
                    &[("name", &c.name)],
                )));
            }
            return Ok(c.status.exit_code());
        }
        if gone() {
            return Err(Error::Timeout("the caller stopped waiting".into()));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(std::time::Duration::from_millis(500));
    }
}

/// The exit code the LAST `die` event recorded for container `id`. PURE.
pub(crate) fn exit_from_events(events: &[delonix_node::events::Event], id: &str) -> Option<i32> {
    events
        .iter()
        .rev()
        .find(|e| e.kind == "container" && e.action == "die" && e.id == id)
        .and_then(|e| e.detail.as_deref()?.strip_prefix("exit=")?.parse().ok())
}

pub(crate) fn cmd_wait(store: &Store, id: &str) -> Result<()> {
    let code = wait_for_exit(store, id, &|| false)?;
    println!("{code}");
    Ok(())
}

/// `stop` then `start` — reuses both wholesale rather than duplicating their
/// (fairly involved) network/namespace re-attach logic. Accepted trade-off:
/// prints 2 lines (one from each half) instead of docker's 1, since neither
/// helper is silence-able without touching either's own callers.
pub(crate) fn cmd_restart(
    images: &ImageStore,
    store: &Store,
    id: &str,
    time: Option<u64>,
) -> Result<()> {
    let c = find(store, id)?;
    if matches!(
        c.status,
        delonix_model::records::Status::Running | delonix_model::records::Status::Paused
    ) {
        // The same grace `stop` gives: `-t`, else the container's own
        // `--stop-timeout`. A flat 10 s SIGKILLed a database configured for 60
        // in the middle of its shutdown.
        cmd_stop(store, id, time.or(c.stop_timeout).unwrap_or(10))?;
    }
    cmd_start(images, store, id)
}

/// Whether another container than `except` already has `name` in
/// `namespace`. PURE.
fn name_taken_in(all: &[Container], namespace: &str, name: &str, except: &str) -> bool {
    all.iter()
        .any(|o| o.id != except && o.namespace == namespace && o.name == name)
}

pub(crate) fn cmd_rename(store: &Store, id: &str, new_name: &str) -> Result<()> {
    if new_name.trim().is_empty() {
        return Err(Error::Invalid("new name cannot be empty".into()));
    }
    if !valid_container_name(new_name) {
        return Err(Error::Invalid(format!(
            "invalid name: '{new_name}' (see the name restrictions on `container run --name`)"
        )));
    }
    let c = find(store, id)?;
    // The same claim `run --name` takes, and a check scoped to the namespace
    // the name lives in. `store.load(new_name)` read an AMBIGUOUS name (one
    // `db` in each of two namespaces) as free — and gave teamA two `db`s — and
    // refused a free name that happened to prefix some container's id.
    let _claim = store.claim_name(&format!("{}.{new_name}", c.namespace))?;
    if name_taken_in(&store.list()?, &c.namespace, new_name, &c.id) {
        return Err(Error::Conflict(format!(
            "a container named '{new_name}' already exists in namespace '{}'",
            c.namespace
        )));
    }
    let old_name = c.name.clone();
    store.update(&c.id, |cur| {
        cur.name = new_name.to_string();
        true
    })?;
    super::ingress_proxy::auto_rename(&c.namespace, &old_name, new_name);
    delonix_node::events::emit(
        &super::util::state_root(),
        "container",
        "rename",
        &c.id,
        new_name,
        Some(&old_name),
    );
    println!("{new_name}");
    Ok(())
}

/// `docker port <container>` — published ports, `hostPort/proto -> containerPort`.
/// The address `container port` shows for a published port.
///
/// **The old answer was the literal `0.0.0.0` whenever the spec carried no
/// address, and this engine's default publish address is `127.0.0.1`.** So the
/// one command an operator reads to audit exposure claimed *every interface* for
/// a port bound to loopback only — measured 2026-09-10: `ss -tlnp` showed
/// `127.0.0.1:31060` for the same port `container port` printed as
/// `0.0.0.0:31060`. The justification on the line was "it is `docker port`'s
/// format, and scripts read it", but docker prints `0.0.0.0` because docker
/// really binds there; copying the FORM inverted the MEANING.
///
/// `fmt_ports`, forty lines up, already got this right for the `ps` column and
/// wrote down why — "inventing one would be an assertion of exposure that may be
/// false". Two readers of the same field with opposite rules, and the inventing
/// one was the auditing one.
///
/// The remaining caveat is stated rather than hidden: the effective address is
/// not persisted with the port, so this recomputes the same default the publish
/// path uses (`DELONIX_PUBLISH_ADDR`, else loopback). Changing that variable
/// between the `run` and this command would make it stale — a narrower gap than
/// a constant that is wrong by default.
pub(crate) fn published_addr_for_display(spec_addr: Option<String>) -> String {
    delonix_sdn::publish_bind_addr(spec_addr.as_deref())
}

pub(crate) fn cmd_port(store: &Store, id: &str) -> Result<()> {
    let c = find(store, id)?;
    if c.ports.is_empty() {
        return Ok(()); // docker prints nothing for a container with no published ports
    }
    for spec in &c.ports {
        // Same fix as `fmt_ports`, and here the old output was absurd rather than
        // just misleading: with `127.0.0.1:19555:80` the `split_once(':')` gave
        // `host_part = "127.0.0.1"` and printed **`19555:80/tcp -> 0.0.0.0:127.0.0.1`**
        // — an address that does not exist, for a service restricted to loopback.
        if let Ok((addr, hp, cp, proto)) = delonix_sdn::parse_publish_addr(spec) {
            println!("{cp}/{proto} -> {}:{hp}", published_addr_for_display(addr));
            // The endpoint clients actually use, on a SECOND line for the same
            // container port, because both are true and they are true at
            // different times: the line above answers only while the workload
            // runs, this one answers whether it runs or not (ADR-0129 F5b). The
            // docker-parseable shape is kept — a script cutting the third field
            // still reads an endpoint on either line.
            let by_pod = c.pod_activation.iter().find(|p| &p.now == spec);
            if let Some(public) = by_pod.map(|p| &p.public).or(c.activation_public.as_ref()) {
                println!(
                    "{}",
                    super::po::tf(
                        "{cont_port}/{proto} -> {endpoint} (held by the activation socket)",
                        &[("cont_port", &cp), ("proto", &proto), ("endpoint", public)]
                    )
                );
            }
        } else {
            println!("{spec}");
        }
    }
    Ok(())
}

/// Remove an ALREADY resolved container (`cmd_rm` resolves the id first). Extracted
/// so kind mode's `cluster delete` can remove nodes without going through strings.
pub(crate) fn remove_container(
    images: &ImageStore,
    store: &Store,
    c: &Container,
    force: bool,
) -> Result<()> {
    let pid = c.pid;
    runtime::remove(store, c, force)?;
    unpublish_ports(c, pid);
    let _ = images.unmount_rootfs(&c.id);
    purge_container_dir(images, &c.id);
    Ok(())
}

/// Deletes a container's directory, falling back to the mapped-userns remover
/// when the plain path cannot.
///
/// BUG FIXED HERE, found by the chaos harness and not by any test. `rm` left the
/// ENTIRE flat rootfs behind — measured at 39 MiB for a `redis:7-alpine`, ~1.2
/// GiB per 30 containers — while reporting success, with the record already
/// deleted so nothing pointed at the orphan any more. Root cause: EACCES.
/// A rootless container's tree contains directories the extraction left
/// read-only, and files written inside a mapped userns as SUBUIDs; the calling
/// uid cannot unlink through them, and `remove_dir_all`'s error was discarded.
///
/// This is the disk-pressure incident class this engine has already suffered
/// once (49 orphan rootfs directories, ~45 GiB, kubelet tainting the node).
///
/// The remedy already existed on both sides and was simply never wired:
/// `ImageStore::container_path` was added — its doc comment says "so `rm` can
/// remove it in a mapped userns (subuid files) via the runtime" — and
/// `remove_tree_mapped` is the runtime helper that does it, already used by
/// `volume rm` and `system prune`. `container_path` had **zero callers**: the
/// same "public API waiting for its first caller" trap this codebase has paid
/// for three times (`mount_live`, `set_net_rate`, `update_limits`), and here it
/// cost a silent disk leak.
///
/// Plain removal FIRST (cheap, no fork, and the only thing needed when there are
/// no subuids); the mapped re-exec only as the fallback.
fn purge_container_dir(images: &ImageStore, id: &str) {
    if images.remove_container_dir(id) {
        return;
    }
    let path = images.container_path(id);
    runtime::remove_tree_mapped(&path);
    if path.exists() {
        super::output::warn(&super::po::tf(
            "container directory {path} could not be removed — reclaim it with `delonix system prune`",
            &[("path", &path.display().to_string())],
        ));
    }
}

/// `container prune` — the container half of `system prune`, on its own.
///
/// It exists because the global prune was all-or-nothing: an operator who only
/// wanted the stopped containers gone also had every unused image and CAS blob
/// swept out from under them, with no way to say no to that half. The sweep
/// itself is not reimplemented here — it is the same `prune::sweep_containers`
/// that `system prune` calls, so the two can never disagree about what a
/// stopped container leaves behind.
fn cmd_prune(images: &ImageStore, store: &Store, force: bool) -> Result<()> {
    let doomed = super::prune::doomed_containers(store)?;
    let preview = (!doomed.is_empty()).then(|| {
        super::prune::listed(
            &super::prune::by_count(
                doomed.len(),
                super::po::t("1 stopped container will be removed:"),
                super::po::tf(
                    "{n} stopped containers will be removed:",
                    &[("n", &doomed.len().to_string())],
                ),
            ),
            &doomed,
        )
    });
    if !super::prune::confirm(
        force,
        super::po::t(
            "`container prune` removes every stopped container — pass --force to confirm when not \
             on a terminal",
        ),
        preview,
        super::po::t(
            "Orphan rootfs directories, empty cgroups and stale host ports go too. Continue? [y/N]",
        ),
    )? {
        return Ok(());
    }

    let c = super::prune::sweep_containers(images, store, false)?;
    let mut tally = super::output::Tally::done();
    tally
        .add(super::po::t("stopped containers"), c.containers as u64)
        .add(super::po::t("orphan directories"), c.dirs as u64)
        .add(super::po::t("cgroups"), c.cgroups as u64)
        .add(super::po::t("host ports"), c.ports as u64)
        .add(super::po::t("slirp processes"), c.slirps as u64)
        .add(super::po::t("ingress references"), c.refs as u64);
    super::prune::print_freed(&tally, Some(c.freed));
    Ok(())
}

/// Resolve the token the user typed for `rm --namespace`. A BARE name is tried
/// as `<ns>/<name>` first (the unambiguous form `find` already understands), so
/// a container created with `run --namespace team` is removable by name — the
/// symmetric counterpart of `ps -n`. Falls back to the raw token when the
/// qualified form does not resolve, so an id or prefix still works even if the
/// caller redundantly passed `--namespace`; a slash or absent `--namespace`
/// leaves the token untouched. Pure string-shaping — the single authoritative
/// lookup still happens in `cmd_rm`'s `find`.
pub(crate) fn resolve_rm_query(store: &Store, token: &str, namespace: Option<&str>) -> String {
    match namespace {
        Some(ns) if !token.contains('/') => {
            let qualified = format!("{ns}/{token}");
            if find(store, &qualified).is_ok() {
                qualified
            } else {
                token.to_string()
            }
        }
        _ => token.to_string(),
    }
}

/// Docker/Podman parity: `rm -f` of something that does not exist is not an
/// error. BUG FIXED HERE: `rm -f` and `volume rm -f` of an absent name exited
/// 4, where docker and podman exit 0, so a cleanup under `set -e` (`rm -f x
/// || true` is the workaround nobody should need) stopped on the first thing
/// already gone. Only a NOT-FOUND for the name itself is skipped: an
/// ambiguous name, a store error or a failure while removing still fail. Kept
/// at the CLI dispatch, so the callers that remove through `cmd_rm` and still
/// want to know about an absence (compose, stack) are untouched.
pub(crate) fn rm_force_skips(force: bool, lookup: Option<&Error>) -> bool {
    force && lookup.is_some_and(|e| e.is_not_found())
}

pub(crate) fn cmd_rm(images: &ImageStore, store: &Store, id: &str, force: bool) -> Result<()> {
    let c = find(store, id)?;
    destroy_container(images, store, &c, c.pid, force)?;
    println!("{}", c.id);
    Ok(())
}

/// Everything `rm` does to a container, shared by every `--rm` (foreground,
/// watcher, supervisor) so no copy loses a step. `slirp_pid` is the pid its
/// init had: an exited container's record no longer carries it.
fn destroy_container(
    images: &ImageStore,
    store: &Store,
    c: &Container,
    slirp_pid: Option<i32>,
    force: bool,
) -> Result<()> {
    runtime::remove(store, c, force)?;
    super::hibernate::forget_units(c);
    unpublish_ports(c, slirp_pid);
    // De-register from the L7 proxy (`--expose`) — removes the route + SIGHUP.
    //
    // UNCONDITIONAL on purpose. This used to be guarded by `c.expose.is_some()`, and the
    // guard made the call DEAD: `--expose` never reaches disk (measured — the re-exec spec
    // carries `expose: 8080` into the 2nd pass, but every persisted record has `expose:
    // null`; see `docs/discovery/46_GAPS_ENCONTRADOS.md` §4.1). So `rm` left the auto-route
    // behind, pointing at an SDN address that IPAM then hands to SOMEONE ELSE — the next
    // container to get that IP silently receives traffic addressed to the dead container's
    // `<name>.<namespace>.delonix.internal`.
    //
    // The guard was an optimization that bought nothing and could only cost correctness:
    // `auto_deregister` is already idempotent and its own contract is "if the container was
    // not registered, does nothing" — `with_auto_locked` short-circuits without writing (and
    // without rebuilding the proxy) when the route list is unchanged. Deriving a cleanup from
    // a record field is exactly the shape that failed here; the container's NAME is the key,
    // and we have it.
    super::ingress_proxy::auto_deregister(&c.name, &c.namespace);
    let _ = images.unmount_rootfs(&c.id);
    // Then the definitive DESTROY of the container's directory (with the flat `rootfs/`).
    // `unmount_rootfs` PRESERVES it on purpose (it's the container's state, for
    // `start` to reuse); only `rm` may delete it. Without this the rootfs was left
    // orphaned forever: 49 directories (45 GiB) piled up in a single test session,
    // and the kubelet marked the node with `disk-pressure`. The `purge_container_dir`
    // doc already said "called by `rm`" — but it wasn't.
    purge_container_dir(images, &c.id);
    delonix_node::events::emit(
        &super::util::state_root(),
        "container",
        "remove",
        &c.id,
        &c.name,
        None,
    );
    Ok(())
}

/// Gives every knob FinOps holds on a live workload straight back, and records
/// why in the event log (ADR-0129 D4).
///
/// Reads the knobs exactly as the reclaim pass does, through
/// `regulate::sample` with a ZERO window — nothing here ranks workloads, so
/// there is no share to measure and no second to wait.
///
/// Silent on failure on purpose: this is an OPTIMISATION of the timer's own
/// release, not a replacement for it. A container whose cgroup has just gone
/// away must not make an `exec` print an error about a knob.
fn finops_release_now(c: &delonix_compute::Container, why: &str) {
    let root = super::util::state_root();
    if !delonix_linux::finops_reclaim::holds(&root, &c.id, delonix_linux::regulate::Knob::CpuWeight)
        && !delonix_linux::finops_reclaim::holds(
            &root,
            &c.id,
            delonix_linux::regulate::Knob::MemoryHigh,
        )
    {
        return; // The common case: nothing is held, so nothing is read.
    }
    let sampled =
        delonix_linux::regulate::sample(std::slice::from_ref(c), std::time::Duration::ZERO);
    let Some(w) = sampled.first() else {
        return;
    };
    for a in delonix_linux::finops_reclaim::release_all(&root, w, why) {
        if delonix_linux::finops_reclaim::apply(&root, w, &a).is_ok() {
            delonix_node::events::emit(
                &root,
                "finops",
                &format!("release {}", a.knob().as_str()),
                &w.id,
                &w.name,
                Some(a.reason()),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_exec(
    images: &ImageStore,
    store: &Store,
    id: &str,
    detach: bool,
    interactive: bool,
    tty: bool,
    env: &[String],
    env_file: &[String],
    workdir: Option<&str>,
    user: Option<&str>,
    privileged: bool,
    command: &[String],
) -> Result<()> {
    let c = find(store, id)?;
    // THE FAST OUT (ADR-0129 D4). Somebody is about to do work in this
    // container; whatever share FinOps took from it while it looked idle goes
    // back NOW, not at the next timer pass, which could be a minute away.
    // Best effort by design: if the restore fails, the reclaim pass sees the
    // work in the ledger and releases the knob itself.
    finops_release_now(&c, "exec: the workload is being used");
    // No command: the interactive-shell fallback. `container ssh` used to be a
    // separate verb for exactly this substitution — removed, folded in here
    // (docs/discovery/51_CLI_INVENTARIO.md §10.4: the name promised SSH and
    // delivered `exec -t` with a default command, which `exec` itself can do).
    //
    // `command -v bash`, never `exec bash 2>/dev/null || exec sh` (what
    // `container ssh` used to run): a failed `exec` in a non-interactive POSIX
    // shell terminates that shell on the spot instead of falling through to the
    // `||` — measured live against busybox and dash, not assumed. `container
    // ssh` carried this exact bug on any image without `bash` (alpine
    // included): the fallback it promised never ran. `command -v` only tests
    // for the binary, so the failure never reaches `exec`.
    let fallback;
    let command: &[String] = if command.is_empty() {
        fallback = vec![
            "/bin/sh".into(),
            "-c".into(),
            "command -v bash >/dev/null 2>&1 && exec bash || exec sh".into(),
        ];
        &fallback
    } else {
        command
    };
    // `container_fs_root` and not a path built here: an `exec` targets a RUNNING
    // container, so it resolves to `/proc/<pid>/root` — the merged tree as the
    // container itself sees it, which is the only view that works whether the
    // rootfs is an overlay or the legacy flat copy. A numeric `-u` never reaches
    // this at all.
    // `-u` resolves BOTH the uid/gid and the supplementary groups the image's
    // `/etc/group` grants that user (getgrouplist), so `exec -u` matches
    // docker/podman — which list a dozen groups for `exec -u 0` where delonix
    // showed none. The rootfs is read once (it is the same `/proc/<pid>/root`).
    let (user_override, user_groups) = match user {
        Some(u) => {
            let root = container_fs_root(images, &c)?;
            let rootfs = root.path();
            let resolved = resolve_run_user(&rootfs.to_string_lossy(), u)?;
            let groups = delonix_oci::rootfs_user::supplementary_groups(rootfs, u);
            (Some(resolved), groups)
        }
        None => (None, Vec::new()),
    };
    // `--secret` (env mode) values are no longer baked into `c.env` — they are
    // resolved from the vault at spawn time and live only in the init process's
    // memory. An `exec` therefore has to resolve them too, or a debugging shell
    // would silently see a DIFFERENT environment from the container's own process
    // (docker's `exec` inherits the container's env). `extra_env` is exactly the
    // right channel: applied on top for this call only, never persisted.
    //
    // The explicit `-e` comes LAST so it still wins over a vault value, matching
    // the precedence the flag already had.
    let mut extra_env: Vec<String> = Vec::new();
    if !c.secret_files && !c.secrets.is_empty() {
        if let Ok(ss) = delonix_state::SecretStore::open(super::util::state_root()) {
            extra_env.extend(c.vault_env(ss.resolve_env(&c.secrets)));
        }
    }
    // Same for `--config` (env mode) — the cleartext sibling — so an `exec` shell
    // sees the container's own environment, configs included.
    if !c.config_files && !c.configs.is_empty() {
        if let Ok(cs) = delonix_state::ConfigStore::open(super::util::state_root()) {
            extra_env.extend(c.vault_env(cs.resolve_env(&c.configs)));
        }
    }
    // `--env-file` (docker `exec --env-file`): each file's `KEY=VAL` lines, in the
    // order the files were given, applied BEFORE the explicit `-e` below so a `-e`
    // on the same key still wins — the same precedence `run --env-file` has, and
    // the SAME parser (`delonix_model::secret::parse_env_file`, via
    // `secret::load_env_file`, which also accepts `-` for stdin and resolves a
    // relative path against the current directory).
    for f in env_file {
        let map = super::secret::load_env_file(std::path::Path::new("."), std::path::Path::new(f))?;
        for (k, v) in map {
            extra_env.push(format!("{k}={v}"));
        }
    }
    extra_env.extend(env.iter().cloned());
    let overrides = runtime::ExecOverrides {
        extra_env: &extra_env,
        workdir,
        user: user_override,
        supplementary_groups: &user_groups,
        // An interactive `exec` runs for as long as the user wants it to.
        timeout_secs: None,
        // `exec -d`: the grandchild daemonizes inside the container and the CLI
        // returns right after launching it (docker `exec -d`). Mutually
        // exclusive with `-i`/`-t`, enforced by clap at parse time.
        detach,
        // `exec --privileged`: elevate THIS call's caps/seccomp/AppArmor only;
        // OR-ed with the container's own `privileged`, never weakening the
        // default (docker `exec --privileged`).
        privileged,
        // `container exec` writes to the user's terminal, as docker's does.
        output_fd: None,
        // Without `-i` the command reads `/dev/null`, as docker's does; with
        // `-t` the pty is its stdin either way.
        stdin_null: exec_stdin_is_null(interactive, tty),
    };
    // Full capabilities without seccomp or AppArmor, in a running container:
    // the node's policy decides this as it decides `run --privileged`. It was
    // the one door `denyPrivileged` did not guard.
    if privileged && !c.privileged {
        super::policy::enforce(
            &super::util::state_root(),
            &c.name,
            &super::policy::Request::container(&c.image, true, false),
        )?;
    }
    let code = runtime::exec_with(&c, command, tty, &overrides)?;
    std::process::exit(code);
}

/// `container inspect` — dumps the full spec stored in the Store (the runtime's
/// source of truth), as a docker-style JSON array.
/// `container exists` — Podman's existence probe. Resolves `id` the same way
/// `inspect`/`rm` do (via `find`) and maps the outcome to an exit code ONLY: 0
/// when the container is in the store, 1 otherwise. Prints nothing on either
/// path, matching `podman container exists`.
fn cmd_exists(store: &Store, id: &str) -> Result<()> {
    match find(store, id) {
        Ok(_) => Ok(()),
        Err(_) => std::process::exit(1),
    }
}

fn cmd_inspect(store: &Store, ids: &[String]) -> Result<()> {
    let mut cs = Vec::new();
    for id in ids {
        let mut c = find(store, id)?;
        reconcile_with_diagnostics(store, &mut c);
        let enforced = runtime::limits_enforced(&c);
        let mut v = serde_json::to_value(&c).map_err(|e| Error::Invalid(e.to_string()))?;
        // The record's `memory_max`/`cpus` are what was ASKED; this says
        // whether the kernel holds the process to them right now (`null`
        // when it is not running). See `runtime::limits_enforced`.
        if let Some(obj) = v.as_object_mut() {
            obj.insert("limits_enforced".into(), serde_json::json!(enforced));
        }
        cs.push(v);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&cs).map_err(|e| Error::Invalid(e.to_string()))?
    );
    Ok(())
}

/// `container pause`/`unpause` — cgroup v2 freezer.
///
/// **Needs cgroup delegation**: in rootless without it (`systemd-run --user
/// --scope -p Delegate=yes`, or a unit with `Delegate=yes`), `cgroup.freeze`
/// isn't writable and this fails — not a bug, it's the model.
pub(crate) fn cmd_freeze(store: &Store, id: &str, frozen: bool) -> Result<()> {
    let c = find(store, id)?;
    runtime::set_frozen(&c, frozen)?;
    println!("{}", short_id(&c.id));
    Ok(())
}

/// `container commit` — the container's current rootfs becomes a new image.
///
/// **Two paths, the SAME as `delonix build`** (see `cmd::build`): in rootless the
/// rootfs is FLAT (no overlay, so no upperdir to take a diff from) and the whole
/// rootfs is packaged with `commit_flat_rootfs`; in root there's an overlay and
/// `commit_upper` takes just the diff layer, which is much cheaper.
///
/// An earlier version elsewhere only did the overlay path and, in rootless,
/// blew up with "failed to package the diff: No such file or directory" — the
/// upperdir doesn't exist. Porting without this would be porting the bug.
fn cmd_commit(images: &ImageStore, store: &Store, id: &str, tag: &str) -> Result<()> {
    delonix_oci::image::check_reference(tag)?;
    let c = find(store, id)?;
    // By id first: the tag may be gone, or name a newer image by now (#1796).
    let base = c
        .image_id
        .as_deref()
        .and_then(|id| images.resolve(id).ok())
        .map_or_else(|| images.resolve(&c.image), Ok)
        .map_err(|_| {
            Error::Invalid(format!(
                "the container's base image '{}' no longer exists",
                c.image
            ))
        })?;
    let img = if runtime::is_rootless() {
        // `container_fs_root` resolves the three layouts AND, for an overlay
        // container, insists it be running: packing a stopped one would read an
        // empty `merged/` and publish an EMPTY image while reporting success —
        // the same dishonest-report class this engine treats as its worst bug.
        // A running container packs from `/proc/<pid>/root`, which is the merged
        // tree including every write the container has made.
        let rootfs = container_fs_root(images, &c)?;
        images.commit_flat_rootfs(
            rootfs.path(),
            c.command.clone(),
            Vec::new(),
            c.env.clone(),
            c.workdir.clone().unwrap_or_default(),
            // The base image's USER survives a commit: it was an empty string
            // here, so a committed image silently lost the user its base declared.
            base.config.user.clone(),
            tag,
            &base.config.architecture,
            // `container commit` inherits the base's health check, the same way
            // the overlay path (`commit_container`) already did.
            base.config.healthcheck.clone(),
            // A committed image inherits the base's EXPOSEd ports, the same way
            // the overlay `commit_container` path does.
            base.config.exposed_ports.clone(),
            &images.declared(&base),
            // Packed from the host side: owners go into the layer as the
            // container sees them, not as host uids (see `pack_rootfs_tar`).
            &runtime::container_ids,
        )?
    } else {
        let layer = images.commit_upper(&c.id)?; // tar of the upperdir → CAS
        images.commit_container(&base, layer, c.command.clone(), c.env.clone(), tag)?
    };
    println!("{}  {}", img.short_id(), img.repo_tags.join(", "));
    Ok(())
}

/// The unit stem for a workload's activation units, `delonix-activate-<name>`.
///
/// PURE, and sanitising: a systemd unit name takes `A-Za-z0-9:_.\` and `-`,
/// while a container name may carry an `@` (which would make the file a
/// TEMPLATE instance systemd never starts as written). Every other byte
/// becomes `-`.
pub(crate) fn activation_stem(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("delonix-activate-{safe}")
}

/// The one other container whose stem would be the SAME file, if there is one.
///
/// PURE, over the names the store holds. A container name is unique on the node
/// (see the `already exists` refusal above), but two DIFFERENT names can
/// sanitise onto one stem (`a@b` and `a-b`), and the second `--install-units`
/// would then silently overwrite the first one's units and leave its port held
/// by a socket pointing at the wrong backend. Refused instead.
fn activation_stem_collision<'a>(
    name: &str,
    others: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let stem = activation_stem(name);
    others
        .filter(|o| *o != name)
        .find(|o| activation_stem(o) == stem)
        .map(|o| o.to_string())
}

/// PURE, so the socket can be asserted on without writing anything — the same
/// reason `service_unit_text` is pure for the timers.
pub(crate) fn activation_socket_unit_text(kind: &str, name: &str, listen: &str) -> String {
    format!(
        "# Written by `delonix {kind} activate {name} --install-units`.\n\
         # Revert: delonix {kind} activate {name} --uninstall-units\n\
         [Unit]\n\
         Description=Delonix activation socket for {name}\n\
         \n\
         [Socket]\n\
         ListenStream={listen}\n\
         Accept=no\n\
         \n\
         [Install]\n\
         WantedBy=sockets.target\n"
    )
}

/// PURE, for the same reason. `{stem}` names its own socket so the pair cannot
/// be mixed up, and `ExecStartPre` is THE VERB: the spike's first version put a
/// generated shell loop here, which budgeted 20s, returned 0 regardless, and
/// let the proxy splice to a backend that had not come up — the client then saw
/// an unexplained `http=000` and the measurement blamed activation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn activation_proxy_unit_text(
    stem: &str,
    kind: &str,
    name: &str,
    exe: &str,
    proxyd: &str,
    backend: &str,
    timeout: u64,
    exit_idle: u64,
) -> String {
    format!(
        "# Written by `delonix {kind} activate {name} --install-units`.\n\
         # Revert: delonix {kind} activate {name} --uninstall-units\n\
         [Unit]\n\
         Description=Delonix activation of {name}: start it on the first packet, then proxy\n\
         Requires={stem}.socket\n\
         After={stem}.socket\n\
         \n\
         [Service]\n\
         # The activator is a VERB, not a generated shell loop: it is idempotent\n\
         # and its readiness wait fails LOUDLY, so the proxy below never splices\n\
         # to a backend that has not come up.\n\
         ExecStartPre={exe} {kind} activate {name} --timeout {timeout}\n\
         ExecStart={proxyd} --exit-idle-time={exit_idle}s {backend}\n\
         # The first start after a reboot also brings the node's network holder up,\n\
         # inside this unit. The default would kill it when the proxy leaves, and\n\
         # every container on the node would lose its network with it.\n\
         KillMode=process\n\
         # systemd's own default would kill the wait at 90s no matter what\n\
         # --timeout says; +30s leaves the LOUD failure to the verb.\n\
         TimeoutStartSec={start_budget}s\n",
        start_budget = timeout + 30
    )
}

/// The ONE published tcp mapping an activation fronts, read from the record's
/// own publish specs.
#[derive(Debug)]
pub(crate) struct Published {
    /// Its index in `ports`, so the swap rewrites THAT spec and leaves the rest
    /// of them exactly as the operator wrote them.
    pub(crate) index: usize,
    pub(crate) addr: String,
    pub(crate) host_port: String,
    pub(crate) cont_port: String,
}

impl Published {
    /// `addr:port` — the endpoint, as a client would type it.
    pub(crate) fn endpoint(&self) -> String {
        format!("{}:{}", self.addr, self.host_port)
    }
}

/// Refuses anything but EXACTLY ONE tcp mapping: with none there is nothing to
/// proxy to, and with two the socket unit holds one port while the operator
/// believes it fronts both.
///
/// And it refuses a spec that does not NAME its address, for the same reason
/// `fmt_ports` refuses to print `0.0.0.0` for one: the swap has to write that
/// address into both the socket's `ListenStream` and the proxy's target, and
/// inventing one there would MOVE the workload's exposure — narrowing a
/// published service to loopback, or widening a loopback one to the world, in
/// the course of a command about idle memory. Every record this version writes
/// carries the address (see the publish boundary), so this costs nothing in
/// practice and keeps the one case where the record genuinely does not know.
fn activation_published(name: &str, ports: &[String]) -> Result<Published> {
    let mut tcp: Vec<Published> = Vec::new();
    for (index, spec) in ports.iter().enumerate() {
        let (addr, host_port, cont_port, proto) = delonix_sdn::parse_publish_addr(spec)?;
        if proto != "tcp" {
            continue;
        }
        let Some(addr) = addr else {
            return Err(Error::Invalid(super::po::tf(
                "'{name}' does not say which address it publishes '{spec}' on: republish it with an explicit address, as in 127.0.0.1:{spec}",
                &[("name", name), ("spec", spec)],
            )));
        };
        tcp.push(Published {
            index,
            addr,
            host_port,
            cont_port,
        });
    }
    match tcp.len() {
        1 => Ok(tcp.remove(0)),
        0 => Err(Error::Invalid(super::po::tf(
            "'{name}' publishes no tcp port: there is nothing for an activation proxy to forward to",
            &[("name", name)],
        ))),
        n => Err(Error::Invalid(super::po::tf(
            "'{name}' publishes {count} tcp ports: an activation socket fronts exactly one",
            &[("name", name), ("count", &n.to_string())],
        ))),
    }
}

/// The same publish spec on a different HOST port. PURE.
///
/// The `/tcp` suffix is left off because the parser's default IS tcp and
/// `activation_published` only ever hands over a tcp mapping: the shortest spec
/// that still means exactly what the operator's did.
pub(crate) fn republish_on(p: &Published, host_port: u16) -> String {
    format!("{}:{host_port}:{}", p.addr, p.cont_port)
}

/// Every host port the engine's own ledger has already spoken for: the
/// published host ports of every container record, and every activation
/// endpoint a socket unit holds for one. PURE.
///
/// The live bind check alone is not enough, and that is the whole point of
/// keeping a ledger: an ACTIVATED workload is STOPPED most of the time, so its
/// private port is free to bind right now, and handing that same port to a
/// second workload would make the two collide only once both happen to be
/// awake — the kind of failure that arrives weeks later, under load, and that
/// no amount of re-running the command reproduces.
pub(crate) fn reserved_host_ports<'a>(
    cs: impl Iterator<Item = &'a Container>,
) -> std::collections::BTreeSet<u16> {
    let mut out = std::collections::BTreeSet::new();
    for c in cs {
        for spec in &c.ports {
            if let Ok((_, hp, _, _)) = delonix_sdn::parse_publish_addr(spec) {
                if let Ok(n) = hp.parse::<u16>() {
                    out.insert(n);
                }
            }
        }
        let held = c.pod_activation.iter().map(|p| &p.public);
        for ep in c.activation_public.iter().chain(held) {
            if let Some(n) = ep.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()) {
                out.insert(n);
            }
        }
    }
    out
}

/// A free private port on `addr`, chosen from BELOW the kernel's ephemeral
/// range.
///
/// Not `bind((addr, 0))`, which is the obvious way to ask the kernel what is
/// free and the wrong question here: it answers with a port out of the range it
/// also hands out as outbound source ports, and NOTHING holds that port between
/// this call and the workload's next start — which may be days later, because
/// staying stopped is the entire point of activation. A port under
/// `ip_local_port_range` is one the kernel will never give away on its own.
///
/// Two questions, in order: `reserved` is the engine's own ledger (see
/// `reserved_host_ports`), and the bind is for everything on the node that is
/// not ours. A port that passes both can still be taken before the next start,
/// and the engine then refuses that start loudly, by name — the failure mode
/// this cannot remove, only make rare.
pub(crate) fn private_port(addr: &str, reserved: &std::collections::BTreeSet<u16>) -> Result<u16> {
    let low: u16 = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .next()
                .and_then(|n| n.parse::<u16>().ok())
        })
        .unwrap_or(32_768);
    for port in (1024..low).rev() {
        if reserved.contains(&port) {
            continue;
        }
        if std::net::TcpListener::bind((addr, port)).is_ok() {
            return Ok(port);
        }
    }
    Err(Error::Invalid(super::po::tf(
        "no free port under {low} on {addr}: activation has nowhere private to move the workload to",
        &[("low", &low.to_string()), ("addr", addr)],
    )))
}

/// `systemd-socket-proxyd`, or a refusal that names what is missing.
pub(crate) fn socket_proxyd() -> Result<String> {
    for p in [
        "/usr/lib/systemd/systemd-socket-proxyd",
        "/lib/systemd/systemd-socket-proxyd",
    ] {
        if std::path::Path::new(p).exists() {
            return Ok(p.to_string());
        }
    }
    Err(Error::Invalid(
        super::po::t(
            "systemd-socket-proxyd was not found under /usr/lib/systemd: install the systemd package that ships it, or activate this workload from your own front end",
        )
        .to_string(),
    ))
}

/// `container activate` — the VERB (ADR-0129 F5a).
///
/// Idempotent by design, because a socket unit calls it on EVERY first packet
/// and may well race its own previous call: an already-running workload is a
/// success, and the readiness wait then returns as soon as the probe passes.
/// What it must never do is return 0 for something that does not serve — the
/// proxy splices the client's connection the moment this returns.
#[allow(clippy::too_many_arguments)]
fn cmd_activate(
    images: &ImageStore,
    store: &Store,
    id: &str,
    timeout: u64,
    install_units: bool,
    uninstall_units: bool,
    listen: Option<&str>,
    exit_idle: u64,
) -> Result<()> {
    if install_units || uninstall_units {
        return activation_units(images, store, id, listen, timeout, exit_idle, install_units);
    }
    let c = find(store, id)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
    // `start_verb` and not `cmd_start`: it is ALREADY idempotent (an
    // already-running container is a success there, and a PAUSED one is still
    // refused with a reason), and it prints the id exactly once in both cases.
    // Asking its status here first and printing the id again afterwards made
    // the verb print the same id twice, measured.
    super::hibernate::when_there_is_room(
        store,
        &c.name,
        std::slice::from_ref(&c.id),
        deadline,
        || start_verb(images, store, &c.id),
    )?;
    // ALWAYS, even when it was already running: the caller's whole contract is
    // "it serves when this returns", and a container can be `Running` with its
    // service still coming up — which is exactly the window a socket unit opens
    // on, since the first packet arrives while the workload is at its coldest.
    wait_until_healthy(images, store, &c.id, super::hibernate::left(deadline))?;
    // The stop is an event and the activation is another (ADR-0129 F5c), so an
    // operator reading the log afterwards sees a workload sleep and wake rather
    // than inferring it from a gap. Only for a workload that OPTED IN: this verb
    // is usable on its own, and a FinOps event about a workload FinOps never
    // touched would be noise in the one log that should answer «why did this
    // stop?».
    if c.activation_public.is_some() {
        delonix_node::events::emit(
            &super::util::state_root(),
            "finops",
            "activate",
            &c.id,
            &c.name,
            Some("first packet on the activation endpoint"),
        );
    }
    Ok(())
}

/// `--install-units` / `--uninstall-units`: the socket that holds the port and
/// the proxy that splices it, written next to the engine's timers and enabled
/// in the same scope (`system::systemd_unit_dir`) — plus the PORT SWAP and the
/// opt-in it records (ADR-0129 F5b).
fn activation_units(
    images: &ImageStore,
    store: &Store,
    id: &str,
    listen: Option<&str>,
    timeout: u64,
    exit_idle: u64,
    install: bool,
) -> Result<()> {
    let c = find(store, id)?;
    let stem = activation_stem(&c.name);
    let (dir, user_mode) = super::system::systemd_unit_dir();
    let socket_name = format!("{stem}.socket");
    let service_name = format!("{stem}.service");
    let socket = dir.join(&socket_name);
    let service = dir.join(&service_name);

    if !install {
        // systemd is only ASKED about units the engine has reason to think are
        // there: a `disable`/`stop` of a unit file that does not exist prints
        // two of systemd's own failures right before this verb's own «no
        // activation units were installed», which reads like a broken uninstall
        // instead of the no-op it is (measured). The record counts as a reason
        // too — an operator who deleted the files by hand can leave a socket
        // loaded and still holding the port.
        let armed = socket.exists() || service.exists() || c.activation_public.is_some();
        if armed {
            super::system::systemctl(user_mode, &["disable", "--now", &socket_name]);
            super::system::systemctl(user_mode, &["stop", &service_name]);
        }
        let gone = std::fs::remove_file(&socket).is_ok() | std::fs::remove_file(&service).is_ok();
        if armed {
            super::system::systemctl(user_mode, &["daemon-reload"]);
        }
        // Giving the public port back is PART of the revert, not a courtesy: a
        // workload left publishing the private port the swap chose for it is a
        // workload nothing reaches, because the socket that fronted that port
        // is the thing just removed. (index, spec, endpoint) — the endpoint is
        // what the operator is told, the spec is what the record gets.
        let back = c.activation_public.as_ref().and_then(|public| {
            let port = public.rsplit_once(':')?.1.parse::<u16>().ok()?;
            let p = activation_published(&c.name, &c.ports).ok()?;
            Some((
                p.index,
                republish_on(&p, port),
                format!("{}:{port}", p.addr),
            ))
        });
        // The opt-in is cleared whether or not the publish could be restored: a
        // stale one would let the next reclaim pass stop a workload with no
        // activator left to wake it, since F5c reads this field and nothing
        // else.
        if c.activation_public.is_some() {
            let back = back.clone();
            store.update(&c.id, |cur| {
                if let Some((idx, spec, _)) = &back {
                    if let Some(slot) = cur.ports.get_mut(*idx) {
                        *slot = spec.clone();
                    }
                }
                cur.activation_public = None;
                true
            })?;
        }
        println!(
            "{}",
            if gone {
                super::po::tf("activation units removed for {name}", &[("name", &c.name)])
            } else {
                super::po::tf(
                    "no activation units were installed for {name}",
                    &[("name", &c.name)],
                )
            }
        );
        if let Some((_, _, endpoint)) = &back {
            println!(
                "{}",
                super::po::tf(
                    "{name} publishes {endpoint} again at its next start",
                    &[("name", &c.name), ("endpoint", endpoint)]
                )
            );
        }
        return Ok(());
    }

    // Everything that makes the units a lie is refused BEFORE a byte is written.
    if let Some(pod) = c.labels.get(super::pod::POD_LABEL) {
        return Err(Error::Invalid(super::po::tf(
            "'{name}' is a member of pod '{pod}', which sleeps and wakes whole: use `delonix pod activate {pod} --install-units`",
            &[("name", &c.name), ("pod", pod)],
        )));
    }
    let records = store.list()?;
    if let Some(other) = activation_stem_collision(&c.name, records.iter().map(|o| o.name.as_str()))
    {
        return Err(Error::Invalid(super::po::tf(
            "'{name}' and '{other}' would share the unit file {stem}.socket: rename one of them",
            &[("name", &c.name), ("other", &other), ("stem", &stem)],
        )));
    }
    if health_probe(images, &c).is_none() {
        return Err(Error::Invalid(super::po::tf(
            "'{name}' has no health probe, so activation cannot know when it serves: give it --health-cmd, --health-http or --health-tcp",
            &[("name", &c.name)],
        )));
    }
    let published = activation_published(&c.name, &c.ports)?;

    // The public endpoint is, by DEFAULT, the one the workload already
    // publishes — that is the swap: the socket takes the port clients already
    // know, and the workload moves behind it. `--listen` is for the operator
    // who wants activation to change the front door in the same breath.
    let public = match listen {
        None => published.endpoint(),
        Some(listen) => {
            // Validated here and not by `parse_publish_addr`: that one reads a
            // PUBLISH spec (`[addr:]hostPort:contPort`), and feeding it a
            // two-part listen address would silently read the address as the
            // port.
            let bad_listen = || {
                Error::Invalid(super::po::tf(
                    "--listen '{listen}': expected an address and a port, as in 127.0.0.1:8080",
                    &[("listen", listen)],
                ))
            };
            let (listen_addr, listen_port) = listen.rsplit_once(':').ok_or_else(bad_listen)?;
            listen_addr
                .parse::<std::net::Ipv4Addr>()
                .map_err(|_| bad_listen())?;
            let port: u16 = listen_port.parse().map_err(|_| bad_listen())?;
            // A port a SIBLING holds is refused HERE, by the ledger, and not
            // left to a failing `systemctl enable`: the message worth printing
            // is the one that names the other workload. The workload's own
            // published port is not a conflict — taking it is the point.
            if listen_port != published.host_port
                && reserved_host_ports(records.iter().filter(|o| o.id != c.id)).contains(&port)
            {
                return Err(Error::Invalid(super::po::tf(
                    "--listen '{listen}': another container on this node already holds that port",
                    &[("listen", listen)],
                )));
            }
            listen.to_string()
        }
    };

    // The private port the workload moves to, asked of the ledger and then of
    // the kernel. The public endpoint goes in alongside the records, because
    // the socket is about to hold it and the workload must not be sent there.
    let mut reserved = reserved_host_ports(records.iter());
    if let Some(n) = public
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
    {
        reserved.insert(n);
    }
    let private = private_port(&published.addr, &reserved)?;
    let backend = format!("{}:{private}", published.addr);
    let proxyd = socket_proxyd()?;
    // NOT `current_exe()`: this writes a unit file, and an upgrade under a
    // running command makes the kernel report `/usr/local/bin/delonix
    // (deleted)` — a unit written in that window would keep the dead path for
    // good. `own_exe()` drops the marker. `arch_fitness.py` refuses the raw
    // call, and this is the case the rule exists for.
    let exe = delonix_node::own_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "delonix".into());

    // A PAUSED workload still holds its port and cannot be asked to let go: a
    // SIGTERM to a frozen cgroup is delivered only once something thaws it. Said
    // plainly instead of half-swapping a record and leaving `systemctl enable`
    // to fail for a reason that reads like a systemd problem.
    let mut live = find(store, &c.id)?;
    reconcile_with_diagnostics(store, &mut live);
    if live.status == delonix_model::records::Status::Paused {
        return Err(Error::Invalid(super::po::tf(
            "'{name}' is paused and still holds its port: unpause or stop it before arming activation",
            &[("name", &c.name)],
        )));
    }
    // The socket cannot take a port the workload is HOLDING — the F5 spike
    // measured the engine refusing to publish a port something else already
    // has, and here that something else is the workload itself. So the install
    // stops it, and this is the one side effect `--uninstall-units` does not
    // have: the install has a port to free, the uninstall has none. Only when
    // the socket is actually taking that port.
    if public == published.endpoint() && live.status == delonix_model::records::Status::Running {
        // On stderr, as progress and not as a result: a workload whose init
        // ignores SIGTERM takes its whole grace period to go down (measured at
        // 20s for a `python3 -m http.server` as pid 1), and a command that sits
        // silent that long looks hung rather than careful.
        eprintln!(
            "delonix: {}",
            super::po::tf(
                "stopping {name} to hand its port to the socket",
                &[("name", &c.name)]
            )
        );
        // Its OWN grace period (`--stop-timeout`), not a number invented here:
        // the swap is not a reason to kill a workload sooner than the operator
        // said it may take to shut down.
        cmd_stop(store, &c.id, c.stop_timeout.unwrap_or(10))?;
    }

    // The swap is recorded BEFORE a unit is written: if writing one fails, a
    // `--uninstall-units` still finds the public port to give back. And
    // `activation_public` being set IS the opt-in — the only thing that lets a
    // reclaim pass stop this workload (F5c).
    let swapped = republish_on(&published, private);
    let idx = published.index;
    let public_recorded = public.clone();
    store.update(&c.id, |cur| {
        if let Some(slot) = cur.ports.get_mut(idx) {
            *slot = swapped.clone();
        }
        cur.activation_public = Some(public_recorded.clone());
        true
    })?;

    std::fs::create_dir_all(&dir).map_err(|e| Error::Runtime {
        context: "container activate --install-units",
        message: format!("{}: {e}", dir.display()),
    })?;
    std::fs::write(
        &socket,
        activation_socket_unit_text("container", &c.name, &public),
    )
    .map_err(|e| Error::Runtime {
        context: "container activate --install-units",
        message: format!("{}: {e}", socket.display()),
    })?;
    std::fs::write(
        &service,
        activation_proxy_unit_text(
            &stem,
            "container",
            &c.name,
            &exe,
            &proxyd,
            &backend,
            timeout,
            exit_idle,
        ),
    )
    .map_err(|e| Error::Runtime {
        context: "container activate --install-units",
        message: format!("{}: {e}", service.display()),
    })?;
    super::system::systemctl(user_mode, &["daemon-reload"]);
    let armed = super::system::systemctl(user_mode, &["enable", "--now", &socket_name]);
    println!(
        "{}",
        super::po::tf(
            "activation armed at {listen}, forwarding to {backend}",
            &[("listen", &public), ("backend", &backend)]
        )
    );
    // The second line exists so that `container ls` is not a surprise: the
    // workload's own port has CHANGED, and the operator who is not told reads
    // the new one as the one to connect to.
    println!(
        "{}",
        super::po::tf(
            "{name} publishes {backend} from now on: {listen} is held by the socket, stopped or not",
            &[
                ("name", &c.name),
                ("backend", &backend),
                ("listen", &public)
            ]
        )
    );
    if !armed {
        eprintln!(
            "delonix: {}",
            super::po::t("units written but `systemctl enable --now` failed — enable it by hand")
        );
    }
    Ok(())
}

/// `container healthcheck` — runs the image's `HEALTHCHECK` inside it.
/// Exits with 1 on `unhealthy`, to serve as a gate in scripts/CI.
fn cmd_healthcheck(images: &ImageStore, store: &Store, id: &str) -> Result<()> {
    let c = find(store, id)?;
    // `health_command` and not the image's `HEALTHCHECK` alone — the container's
    // own `--health-cmd` wins, exactly as it does for the monitor that writes the
    // `(healthy)`/`(unhealthy)` column. Reading only the image made this verb
    // refuse the one container that is DEFINITELY being health-checked: a
    // `run --health-cmd ... alpine` showed `Up (healthy)` in `ps` while
    // `container healthcheck <it>` answered `image 'alpine:3.20' defines no
    // HEALTHCHECK` and exited 1 — a permanent red in the CI script this verb
    // exists for. The resolution order was already written down one function
    // below; this caller was the one that never used it.
    let probe = health_probe(images, &c).ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "no health probe for '{name}': the container has no --health-cmd and image '{image}' defines no HEALTHCHECK",
            &[("name", &c.name), ("image", &c.image)],
        ))
    })?;
    if !c.is_live() {
        return Err(Error::NotRunning(short_id(&c.id).to_string()));
    }
    // 30s is the default `--health-timeout`; this one-shot verb had no deadline
    // at all before (a hanging probe hung the CLI forever), so a bound is a
    // strict improvement, and the exec form now runs with no `/bin/sh`.
    let code = run_probe(&c, &probe, 30);
    if code == 0 {
        println!("healthy");
        Ok(())
    } else {
        println!("unhealthy (exit {code})");
        std::process::exit(1);
    }
}

/// `container top` — the container's processes, via `cgroup.procs`.
///
/// The PIDs are the HOST's (that's what the cgroup lists); inside the container,
/// with its own PID namespace, the numbers are different. The column says
/// `HOST-PID` so as not to mislead anyone comparing with a `ps` from inside.
pub(crate) fn cmd_top(store: &Store, id: &str) -> Result<()> {
    let c = find(store, id)?;
    if !c.is_live() {
        return Err(Error::NotRunning(short_id(&c.id).to_string()));
    }
    // `Container::cgroup()` is the path the engine TRIED to use
    // (`<slice>/delonix-<id>`); in rootless without delegation the container isn't
    // there. We read init's REAL cgroup from `/proc/<pid>/cgroup` — the same
    // technique as the `cgroup_metric` that `stats` already uses, and which works
    // whatever the delegated base is. An earlier version used the guessed path and
    // gave "cgroup.procs: No such file or directory" on any host without delegation.
    let pid = c
        .pid
        .ok_or_else(|| Error::NotRunning(short_id(&c.id).to_string()))?;
    let procs = cgroup_metric(pid, "cgroup.procs").ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "cannot read cgroup.procs of '{name}' — the container's cgroup is not accessible (rootless without delegation?)",
            &[("name", &c.name)],
        ))
    })?;
    let mut t = output::Table::new(&["HOST-PID", "STATE", "COMMAND"]);
    for line in procs.lines() {
        let pid = line.trim();
        if pid.is_empty() {
            continue;
        }
        // Field 3 of /proc/<pid>/stat, after the comm — which can have spaces and
        // parentheses, hence cutting at the LAST ')'.
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit(')')
                    .next()
                    .map(|r| r.trim().chars().next().unwrap_or('?').to_string())
            })
            .unwrap_or_else(|| "?".into());
        let cmd = std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
            .map(|s| s.replace('\0', " ").trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            // A kernel/zombie process has an empty cmdline — comm is the fallback.
            .or_else(|| {
                std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .ok()
                    .map(|s| s.trim().to_string())
            })
            .unwrap_or_default();
        t.row(vec![pid.to_string(), state, cmd]);
    }
    t.print();
    Ok(())
}

/// `container diff` — the overlay's upperdir IS the diff against the image.
/// Whiteouts (char device 0:0) = `D`(eleted); the rest = `A`(dded/changed).
fn cmd_diff(images: &ImageStore, store: &Store, id: &str) -> Result<()> {
    let c = find(store, id)?;
    let upper = images.root().join("containers").join(&c.id).join("upper");
    if !upper.exists() {
        // Rootless uses a FLAT rootfs (no overlay), so there's no upperdir to take
        // a diff from. Saying so is better than printing nothing and looking like
        // "no changes" — which is a different answer.
        return Err(Error::Invalid(super::po::tf(
            "'{name}' has no overlay upperdir — `diff` compares the overlay with the image, and in rootless the rootfs is flat",
            &[("name", &c.name)],
        )));
    }
    // The image's layers, topmost first. Without the list (a mount made as root)
    // nothing can be told apart from an addition.
    let lowers: Vec<PathBuf> = upper
        .parent()
        .and_then(|d| std::fs::read_to_string(d.join(ImageStore::LOWERS_FILE)).ok())
        .map(|t| t.lines().map(PathBuf::from).collect())
        .unwrap_or_default();
    fn walk(
        lowers: &[PathBuf],
        base: &std::path::Path,
        dir: &std::path::Path,
        out: &mut Vec<(char, String)>,
    ) -> std::io::Result<()> {
        use std::os::unix::fs::FileTypeExt;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let ft = entry.file_type()?;
            if ft.is_char_device() {
                out.push(('D', format!("/{rel}"))); // overlay whiteout = deleted
            } else {
                out.push((added_or_changed(lowers, &rel), format!("/{rel}")));
                if ft.is_dir() {
                    walk(lowers, base, &path, out)?;
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(&lowers, &upper, &upper, &mut out).map_err(|e| Error::Invalid(format!("diff: {e}")))?;
    out.sort_by(|a, b| a.1.cmp(&b.1));
    for (k, p) in out {
        println!("{k} {p}");
    }
    Ok(())
}

/// Names the keys a secret delivered as environment leaves out: `tls.crt` is a
/// key and not a variable name (#1798).
fn warn_file_only_keys(secrets: &[String]) {
    let Ok(vault) = delonix_state::SecretStore::open(super::util::state_root()) else {
        return;
    };
    for name in secrets {
        let keys: Vec<String> = vault
            .load(name)
            .map(|s| s.data.into_keys())
            .into_iter()
            .flatten()
            .filter(|k| !delonix_state::secret::valid_env_key(k))
            .collect();
        if !keys.is_empty() {
            super::output::warn(&super::po::tf(
                "secret '{name}': {keys} cannot be an environment variable and is left out — \
                 `--secret-files` delivers every key as a file",
                &[("name", name), ("keys", &keys.join(", "))],
            ));
        }
    }
}

/// `C` for a path the image has and the container wrote over, `A` for a new one.
/// The topmost layer that names it decides: a whiteout there means it was gone.
fn added_or_changed(lowers: &[PathBuf], rel: &str) -> char {
    use std::os::unix::fs::FileTypeExt;
    match lowers
        .iter()
        .find_map(|l| std::fs::symlink_metadata(l.join(rel)).ok())
    {
        Some(m) if !m.file_type().is_char_device() => 'C',
        _ => 'A',
    }
}

/// `container export` — the container's rootfs as an uncompressed tar, to a
/// file (`-o`) or stdout. Reads the SAME merged tree `commit`/`cp` read (which
/// insists a running overlay container be mounted, so a stopped one is read
/// through its `__ovlhold` and never packs an empty tree). Owners are written
/// as the container sees them (`runtime::container_ids`), matching Docker.
fn cmd_export(
    images: &ImageStore,
    store: &Store,
    id: &str,
    output: Option<&std::path::Path>,
) -> Result<()> {
    let c = find(store, id)?;
    let root = container_fs_root(images, &c)?;
    let tar = delonix_oci::ImageStore::export_rootfs_tar(root.path(), &runtime::container_ids)
        .map_err(|e| Error::Invalid(format!("export: {e}")))?;
    match output {
        Some(path) => {
            std::fs::write(path, &tar)
                .map_err(|e| Error::Invalid(format!("writing {}: {e}", path.display())))?;
            eprintln!(
                "exported {} ({} bytes) to {}",
                c.name,
                tar.len(),
                path.display()
            );
        }
        None => {
            use std::io::Write;
            // Refuse to spew a binary tar onto a terminal, as Docker does.
            if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                return Err(Error::Invalid(
                    "refusing to write a tar archive to a terminal — redirect stdout or use `-o <PATH>`".into(),
                ));
            }
            std::io::stdout()
                .write_all(&tar)
                .map_err(|e| Error::Invalid(format!("writing the tar to stdout: {e}")))?;
        }
    }
    Ok(())
}

/// A container's filesystem root, for `cp`: if it's alive,
/// `/proc/<pid>/root` (which respects the mounts it has, including those that
/// `container update --volume-add` added hot); otherwise, the rootfs on disk.
/// A container's filesystem root, together with anything that has to stay alive
/// for that path to keep meaning something.
///
/// The `hold` is the `__ovlhold` process for a STOPPED overlay container: the
/// merged tree exists only inside its mount namespace, and we reach it through
/// `/proc/<pid>/root`. Dropping this unmounts the overlay by killing its holder,
/// which is why the value has to outlive every use of the path — hence a guard
/// and not a bare `PathBuf`. `HeldChild` kills and reaps in its own `Drop`, so
/// this struct needs none of its own.
struct FsRoot {
    path: std::path::PathBuf,
    /// Underscored because nothing ever READS it: it exists purely so its
    /// `Drop` runs when this struct dies, which is what unmounts the overlay.
    _hold: Option<runtime::HeldChild>,
}

impl FsRoot {
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

fn container_fs_root(images: &ImageStore, c: &Container) -> Result<FsRoot> {
    if let Some(pid) = c.pid.filter(|_| c.is_live()) {
        // `/proc/<pid>/root` of an init that has not finished mounting may still
        // be the HOST's root: a `cp` from it would copy host files, a `commit`
        // would package them. Same refusal as `exec`.
        runtime::require_mounted(c)?;
        return Ok(FsRoot {
            path: std::path::PathBuf::from(format!("/proc/{pid}/root")),
            _hold: None,
        });
    }
    let dir = images.root().join("containers").join(&c.id);
    // A STOPPED overlay container has no readable tree from out here: `merged/`
    // is an empty directory until something mounts the overlay, and an
    // unprivileged `mount(2)` on the host is EPERM. So we borrow the same door
    // the running case uses — a process that holds the mount in its own
    // namespace, read through `/proc/<pid>/root`.
    //
    // Returning the empty `merged/` would be the worst possible answer: `cp`
    // would copy nothing and report success.
    if dir.join(delonix_oci::ImageStore::LOWERS_FILE).exists() {
        let hold = runtime::reexec_mapped_hold(&["__ovlhold", &dir.to_string_lossy()])
            .ok_or_else(|| {
                Error::Invalid(super::po::tf(
                    "could not mount the overlay of the stopped container '{name}' to read it — start it (`delonix container start {name}`)",
                    &[("name", &c.name)],
                ))
            })?;
        let pid = hold.pid();
        return Ok(FsRoot {
            path: std::path::PathBuf::from(format!(
                "/proc/{pid}/root{}",
                dir.join("merged").display()
            )),
            _hold: Some(hold),
        });
    }
    for cand in ["merged", "rootfs"] {
        let p = dir.join(cand);
        if p.exists() {
            return Ok(FsRoot {
                path: p,
                _hold: None,
            });
        }
    }
    Err(Error::Invalid(super::po::tf(
        "container '{name}' stopped and with no rootfs on disk — start it (`delonix container start {name}`)",
        &[("name", &c.name)],
    )))
}

/// Recursive copy for `container cp`.
///
/// SECURITY: never DEREFERENCES a symlink. It recreates one verbatim (as `docker
/// cp` does), and it unlinks any symlink already sitting at the destination
/// before writing. Following even one would reopen the escape that
/// `confine`/`safe_bind_target` closes for the top-level path: a container-rootfs
/// symlink `x -> /etc/shadow` would otherwise redirect a READ out to a host file
/// (the old `std::fs::copy(symlink, dst)` copied the TARGET's bytes), or — when
/// `x` sits on the destination side — redirect a WRITE through it onto a host
/// path. `symlink_metadata` (lstat), never `is_dir`/`copy` (which follow), is
/// what makes that hold at every level of the tree, not just the top.
fn copy_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    let ft = std::fs::symlink_metadata(src)?.file_type();
    // Unlink a symlink planted at `dst` so the node we create lands on a real
    // in-root path instead of being redirected through the link to the host.
    if std::fs::symlink_metadata(dst).is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::remove_file(dst)?;
    }
    if ft.is_symlink() {
        // Copy the LINK, never its target.
        let target = std::fs::read_link(src)?;
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(target, dst)?;
    } else if ft.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // KRN-0003: host-side bulk copy over io_uring (falls back to std::fs::copy
        // on a kernel that refuses it). Same semantics — byte-identical, mode
        // preserved. `src`/`dst` are the already symlink-resolved host paths.
        delonix_oci::uring::copy_file_uring(src, dst)?;
    }
    Ok(())
}

/// Where `container cp` puts `src`, by the rules `docker cp` documents: inside an
/// existing directory under its own name, or AS `dst` when nothing is there. It
/// used to spread a directory's files over the destination, replacing those of
/// the same name, and to fail on a file copied into a directory (#1758).
///
/// `src_arg`/`dst_arg` are the words given, because a trailing `/.` (the contents)
/// or `/` (a directory) is not in the resolved paths. `follow` says whether `dst`
/// is on the host, where a link to a directory is one; in a container the path is
/// already resolved inside its filesystem and a link is never followed.
fn cp_target(
    src: &std::path::Path,
    src_arg: &str,
    dst: PathBuf,
    dst_arg: &str,
    follow: bool,
) -> std::io::Result<PathBuf> {
    let fail = |kind, why: String| Err(std::io::Error::new(kind, why));
    let is_dir = |p: &std::path::Path| {
        let meta = if follow {
            std::fs::metadata(p)
        } else {
            std::fs::symlink_metadata(p)
        };
        meta.is_ok_and(|m| m.is_dir())
    };
    let src_dir = std::fs::symlink_metadata(src)?.is_dir();
    if is_dir(&dst) {
        // `/.` and `.` ask for the contents; `/` has no name to go under.
        let unnamed =
            src_arg == "." || src_arg.ends_with("/.") || src_arg.trim_matches('/').is_empty();
        if src_dir && unnamed {
            return Ok(dst);
        }
        // `..` names no file: it is the directory it leads to.
        let name = match std::path::Path::new(src_arg).file_name() {
            Some(n) => n.to_os_string(),
            None => match src.canonicalize()?.file_name() {
                Some(n) => n.to_os_string(),
                None => return Ok(dst),
            },
        };
        let into = dst.join(name);
        if !src_dir && std::fs::symlink_metadata(&into).is_ok_and(|m| m.is_dir()) {
            return fail(
                std::io::ErrorKind::IsADirectory,
                format!("'{dst_arg}' holds a directory of that name"),
            );
        }
        return Ok(into);
    }
    if std::fs::symlink_metadata(&dst).is_ok() {
        if src_dir {
            return fail(
                std::io::ErrorKind::NotADirectory,
                format!("'{dst_arg}' is a file, and the source is a directory"),
            );
        }
        return Ok(dst);
    }
    // A destination that is not there: its parent must be, and a trailing `/`
    // says a file was meant to go INTO it.
    let parent = dst.parent().filter(|p| !p.as_os_str().is_empty());
    if (dst_arg.ends_with('/') && !src_dir) || parent.is_some_and(|p| !p.exists()) {
        return fail(
            std::io::ErrorKind::NotFound,
            format!("no such directory: '{dst_arg}'"),
        );
    }
    Ok(dst)
}

/// `container cp name:/path -`: `src` as a tar stream, under its own name. Links
/// travel as links.
fn tar_out(src: &std::path::Path, src_arg: &str, out: impl std::io::Write) -> std::io::Result<()> {
    let mut tar = tar::Builder::new(out);
    tar.follow_symlinks(false);
    let name = std::path::Path::new(src_arg).file_name();
    let name = name.map_or_else(|| PathBuf::from("."), PathBuf::from);
    if std::fs::symlink_metadata(src)?.is_dir() {
        tar.append_dir_all(name, src)?;
    } else {
        tar.append_path_with_name(src, name)?;
    }
    tar.finish()
}

/// `container cp - name:/dir`: extracts a tar stream.
///
/// SECURITY: entry by entry, each path resolved by `inside` within the
/// container's filesystem, and never with `Archive::unpack`: that one
/// canonicalizes its destination, and `/proc/<pid>/root/tmp` canonicalizes to
/// the HOST's `/tmp`.
fn untar_into(
    stream: impl std::io::Read,
    inside: impl Fn(&std::path::Path) -> Option<PathBuf>,
) -> std::io::Result<()> {
    use tar::EntryType;
    let escapes = |p: &std::path::Path| {
        std::io::Error::other(format!(
            "'{}' does not resolve inside the container",
            p.display()
        ))
    };
    // A leading `/` would replace the destination in the join, not go under it.
    let relative = |p: &std::path::Path| p.strip_prefix("/").unwrap_or(p).to_path_buf();
    for entry in tar::Archive::new(stream).entries()? {
        let mut entry = entry?;
        let path = relative(&entry.path()?);
        // The parent is resolved and the last name is not: a link already there
        // is replaced, never written through.
        let Some(name) = path.file_name().map(std::ffi::OsStr::to_os_string) else {
            continue; // `./`, the destination itself
        };
        let dir = path.parent().unwrap_or(std::path::Path::new(""));
        let dir = inside(dir).ok_or_else(|| escapes(&path))?;
        std::fs::create_dir_all(&dir)?;
        let to = dir.join(name);
        let there = std::fs::symlink_metadata(&to).ok();
        match entry.header().entry_type() {
            EntryType::Directory if there.is_some_and(|m| m.is_dir()) => continue,
            EntryType::Link => {
                let link = entry.link_name()?.map(|l| relative(&l)).unwrap_or_default();
                let of = inside(&link).ok_or_else(|| escapes(&link))?;
                if of != to {
                    let _ = std::fs::remove_file(&to);
                    std::fs::hard_link(of, &to)?;
                }
            }
            EntryType::Directory
            | EntryType::Regular
            | EntryType::Continuous
            | EntryType::GNUSparse
            | EntryType::Symlink => {
                let _ = std::fs::remove_file(&to);
                entry.unpack(&to)?;
            }
            kind => {
                return Err(std::io::Error::other(format!(
                    "'{}': a {kind:?} entry is not extracted",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

/// Splits `name:/path`. `None` = it's a host path.
///
/// The `:` has to come before any `/`, otherwise `./a:b/c` or an absolute path
/// with `:` in the name would be read as a container.
pub(crate) fn split_cp_arg(s: &str) -> Option<(String, String)> {
    let colon = s.find(':')?;
    if s[..colon].is_empty() || s[..colon].contains('/') {
        return None;
    }
    Some((s[..colon].to_string(), s[colon + 1..].to_string()))
}

/// `container cp` — copies host↔container. Exactly one side is `container:/path`.
pub(crate) fn cmd_cp(images: &ImageStore, store: &Store, src: &str, dst: &str) -> Result<()> {
    // SECURITY: resolve the `container:/path` side CONFINED to the container's
    // rootfs, so neither a `..` nor an image-planted symlink can reach a host
    // path. A RUNNING container's root is `/proc/<pid>/root`, which the kernel
    // confines; a STOPPED one's is a plain host directory (`merged`/`rootfs`, or
    // an `__ovlhold` that does NOT pivot_root), where `root.join(cpath)` + a
    // symlink-following `std::fs::copy` read/wrote host files as the engine — the
    // CVE-2019-14271 class this repo already closes for binds and `COPY` via
    // `safe_bind_target`, and had left `cp` out of (exactly like `write_etc_files`).
    let join_root = |root: &std::path::Path, p: &str| -> Result<PathBuf> {
        runtime::safe_bind_target(&root.to_string_lossy(), p).ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "cp: path '{p}' does not resolve inside the container filesystem",
                &[("p", p)],
            ))
        })
    };
    match (split_cp_arg(src), split_cp_arg(dst)) {
        (Some((name, cpath)), None) if dst == "-" => {
            let c = find(store, &name)?;
            let root = container_fs_root(images, &c)?;
            tar_out(
                &join_root(root.path(), &cpath)?,
                &cpath,
                std::io::stdout().lock(),
            )
            .map_err(|e| Error::Invalid(format!("cp: {e}")))?;
        }
        (None, Some((name, cpath))) if src == "-" => {
            let c = find(store, &name)?;
            let root = container_fs_root(images, &c)?;
            if !join_root(root.path(), &cpath)?.is_dir() {
                return Err(Error::Invalid(super::po::tf(
                    "cp: '{p}' is not a directory in the container — a tar stream is extracted into one",
                    &[("p", &cpath)],
                )));
            }
            untar_into(std::io::stdin().lock(), |inside| {
                runtime::safe_bind_target(
                    &root.path().to_string_lossy(),
                    &std::path::Path::new(&cpath).join(inside).to_string_lossy(),
                )
            })
            .map_err(|e| Error::Invalid(format!("cp: {e}")))?;
        }
        (Some((name, cpath)), None) => {
            let c = find(store, &name)?;
            let root = container_fs_root(images, &c)?;
            let from = join_root(root.path(), &cpath)?;
            cp_target(&from, &cpath, PathBuf::from(dst), dst, true)
                .and_then(|to| copy_recursive(&from, &to))
                .map_err(|e| Error::Invalid(format!("cp: {e}")))?;
        }
        (None, Some((name, cpath))) => {
            let c = find(store, &name)?;
            let root = container_fs_root(images, &c)?;
            let from = std::path::Path::new(src);
            let to = join_root(root.path(), &cpath)?;
            cp_target(from, src, to, &cpath, false)
                .and_then(|to| copy_recursive(from, &to))
                .map_err(|e| Error::Invalid(format!("cp: {e}")))?;
        }
        _ => {
            return Err(Error::Invalid(
                super::po::t(
                    "usage: delonix container cp <SRC> <DST> — exactly one of the sides is `container:/path`",
                )
                .into(),
            ));
        }
    }
    Ok(())
}

/// `container mount` (Podman) — prints the host path to the container's rootfs.
///
/// A RUNNING container is reached through `/proc/<pid>/root` (its merged tree
/// exists only inside its own mount namespace, and that path is valid only
/// while it runs). A stopped container's rootfs is read straight off disk via
/// `existing_rootfs_path`, which for a flat rootless container is a real,
/// usable directory. Deliberately does NOT spawn an `__ovlhold` to expose a
/// stopped overlay's `merged/`: that path would die with this process and leave
/// the caller holding a dangling `/proc` path — `cp`/`commit` use the hold
/// because they consume the tree within the same call; `mount` hands the path
/// back and returns.
fn cmd_mount(images: &ImageStore, store: &Store, id: &str) -> Result<()> {
    let c = find(store, id)?;
    let path = if c.is_live() {
        container_fs_root(images, &c)?.path().to_path_buf()
    } else {
        images.existing_rootfs_path(&c.id).ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "container '{name}' is stopped and has no rootfs on disk — start it or `run` it again",
                &[("name", &c.name)],
            ))
        })?
    };
    println!("{}", path.display());
    Ok(())
}

/// `container unmount`/`umount` (Podman) — the counterpart of `mount`.
///
/// An honest no-op: `mount` only PRINTS an existing path, it never creates a
/// new mount this verb would tear down. A running container's overlay is held
/// by its own init; a flat rootless rootfs is a plain directory nobody mounted.
/// So there is nothing to release — the container is left in exactly the same
/// state. The id is still resolved, so an unknown container is a clean error
/// rather than a silent success.
fn cmd_unmount(store: &Store, id: &str) -> Result<()> {
    let _ = find(store, id)?;
    Ok(())
}

/// `container clone` (Podman) — a new STOPPED container from an existing one's
/// configuration.
///
/// Copies the stored spec verbatim — image, command, env, mounts, limits,
/// caps, labels, ports, network — under a fresh id and name, provisions the
/// clone's OWN rootfs from the image (the same run-layer call `create` reaches
/// through `resolve_run`), and persists it in `Created` state WITHOUT starting
/// it. Everything that describes a RUNNING instance rather than the
/// configuration (pid, assigned IP, firewall, health) is reset, so the clone is
/// born exactly as `create` would leave it; `container start` launches it.
fn cmd_clone(images: &ImageStore, store: &Store, id: &str, new_name: Option<&str>) -> Result<()> {
    let src = find(store, id)?;
    // The base image must still exist: the clone's fresh rootfs is unpacked from
    // it, exactly as `create` does (see `cmd_commit` for the same guard).
    let img = images.resolve(&src.image).map_err(|_| {
        Error::Invalid(super::po::tf(
            "the container's base image '{image}' no longer exists",
            &[("image", &src.image)],
        ))
    })?;
    // Podman's default clone name is `<source>-clone`.
    let name = new_name
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}-clone", src.name));
    // The same name-claim + uniqueness check `cmd_run` performs, keyed
    // identically (`<namespace>.<name>`), so a clone and a concurrent
    // `run --name` of the same name serialise instead of both persisting.
    let _name_claim = store.claim_name(&format!("{}.{}", src.namespace, name))?;
    if let Some(dup) = store
        .list()?
        .iter()
        .find(|c| c.name == name && c.namespace == src.namespace)
    {
        return Err(Error::Conflict(super::po::tf(
            "the name '{name}' is already in use in namespace '{ns}' by container {id} — pick another or remove it first",
            &[
                ("name", name.as_str()),
                ("ns", src.namespace.as_str()),
                ("id", dup.short_id()),
            ],
        )));
    }
    let new_id = generate_id();
    // Provision the clone's own rootfs from the image — the reachable run-layer
    // plumbing `create` uses via `resolve_run`. Without it the clone would have a
    // record but no tree, and `start` would refuse it ("rootfs ... no longer
    // exists"). Not ephemeral: a clone is a persistent stopped container.
    images.prepare_container_rootfs(&img, &new_id, false)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut nc = src.clone();
    nc.id = new_id.clone();
    nc.name = name;
    nc.status = Status::Created;
    nc.created_unix = now;
    nc.pid = None;
    nc.pid_starttime = None;
    nc.ip = None;
    nc.firewall = None;
    nc.health_state = None;
    nc.stopped_by_user = false;
    // The sockets are the source's: a clone that kept the opt-in would be stopped
    // when idle with nothing to start it again.
    super::hibernate::put_ports_back(&mut nc);
    nc.activation_public = None;
    store.save(&nc)?;
    delonix_node::events::emit(
        &super::util::state_root(),
        "container",
        "create",
        &nc.id,
        &nc.name,
        Some(&src.image),
    );
    println!("{new_id}");
    Ok(())
}

/// `container checkpoint` (Podman) — refuses, actionably: CRIU is not integrated.
///
/// Freezing a live container's process tree to disk needs CRIU, which this
/// engine does not yet drive. Returns [`Error::Unavailable`] (a non-zero exit
/// distinct from a bad argument) rather than panicking or silently doing
/// nothing — the one thing this engine must never do is report a success it did
/// not perform.
fn cmd_checkpoint(store: &Store, id: &str) -> Result<()> {
    let c = find(store, id)?;
    Err(Error::Unavailable(format!(
        "checkpoint of '{}' needs CRIU, which this engine does not yet integrate — \
         there is no way to freeze a running container to disk here yet",
        c.name
    )))
}

/// `container restore` (Podman) — refuses, actionably: CRIU is not integrated.
///
/// The counterpart of `checkpoint`; same reasoning and same [`Error::Unavailable`].
fn cmd_restore(store: &Store, id: &str) -> Result<()> {
    let c = find(store, id)?;
    Err(Error::Unavailable(format!(
        "restore of '{}' needs CRIU, which this engine does not yet integrate — \
         there is no checkpoint on disk to restore from here yet",
        c.name
    )))
}

/// `container describe` — human-readable detail in `kubectl describe` style.
///
/// Complements `inspect` (JSON, for machines/`jq`) rather than replacing it:
/// this is the view for a human to understand a container's state without
/// counting braces. `inspect` remains the stable contract for scripts.
fn cmd_describe(store: &Store, ids: &[String]) -> Result<()> {
    for (i, id) in ids.iter().enumerate() {
        let mut c = find(store, id)?;
        reconcile_with_diagnostics(store, &mut c);
        if i > 0 {
            println!();
        }
        describe_one(&c);
    }
    Ok(())
}

fn describe_one(c: &Container) {
    let mut d = output::Describe::new();
    d.field("Name", &c.name);
    d.field("ID", &c.id);
    // Always shown, `default` included. It decides who can reach this container (the
    // `@dlxns_<ns>` accept + the cross-namespace `ct new` drop), and `vm describe` has
    // printed it since namespaces landed — omitting it here made the isolation boundary
    // invisible on the resource that uses it most.
    d.field("Namespace", &c.namespace);
    d.field(k::IMAGE, &c.image);
    d.field("Command", c.command.join(" "));
    d.field_opt("Workdir", c.workdir.as_deref());
    d.field("Created", output::fmt_local(c.created_unix));

    let uptime = match c.status {
        Status::Running | Status::Paused => c.pid_starttime.and_then(output::uptime_from_starttime),
        _ => None,
    };
    d.field("Status", fmt_status_of(c, uptime));
    match c.pid {
        Some(p) => d.field("PID", p.to_string()),
        None => d.field("PID", "<none>"),
    };
    if let Some(reason) = &c.crash_reason {
        d.field("Crash reason", reason);
        if let Some(ts) = c.crashed_at {
            d.field("Crashed at", output::fmt_local(ts));
        }
    }
    // `user_fallback_to_root` (ADR-0062) used to be an in-process `Notice`
    // only — printed once to the CLI's stderr and otherwise lost, so a
    // container created via CRI (the normal path for a kubelet) left no
    // trace anywhere that an orchestrator reading `describe`/`inspect`
    // could discover that a Pod which declared a non-root `USER` is in
    // fact running as root. Shown unconditionally when it is `true`
    // (never buried behind a flag) — the whole point is that it is not
    // what the operator asked for.
    if c.user_fallback_to_root {
        d.field(
            "User",
            "0 (root) — FALLBACK: the image declares a non-root USER, but this host has no \
             subordinate uid/gid range to map it (ADR-0062)",
        );
    } else if let Some(uid) = c.run_uid {
        d.field(
            "User",
            match c.run_gid {
                Some(gid) => format!("{uid}:{gid}"),
                None => uid.to_string(),
            },
        );
    }
    d.field_opt(k::POD, c.pod.as_deref());

    // ADR-0048 D4: where the login comes from. Never the value here — that is
    // `container ls --credentials --reveal`, so a pasted `describe` leaks nothing.
    let cred = super::credentials::of_container(c, false);
    if cred.source != "none" {
        let (user, password) = cred.cells();
        d.section("Credentials");
        d.sub("User", user);
        d.sub("Password", password);
        d.sub("Source", cred.source);
        d.sub_opt("Note", cred.note.as_deref());
    }

    d.section("Resources");
    d.sub("CPUs", &c.cpus);
    d.sub("Memory", &c.memory_max);
    d.sub_opt("CPU weight", c.cpu_weight.as_deref());
    d.sub_opt("Cpuset", c.cpuset.as_deref());
    d.sub_opt("IO weight", c.io_weight.as_deref());
    d.sub_opt("Nice", c.nice.map(|n| n.to_string()));

    d.section(k::NETWORK);
    // Tells the TRUTH about the three cases `network: None` hides: I asked for
    // host, I asked for none, or I asked for a network and ended up without it.
    // The third is the one that matters — a container like that is alive, with no
    // name resolution and no route to peers, and before this it appeared here as a
    // normal `host`.
    d.sub("Mode", net_mode_display(c));
    d.sub("IP", c.ip.as_deref().unwrap_or("<none>"));
    let svc = super::svc::SvcIndex::load().rows(&c.name, &c.namespace, c.ip.as_deref());
    if !svc.is_empty() {
        d.sub("Services", super::svc::cell(&svc));
    }
    if !c.extra_networks.is_empty() {
        d.sub(
            "Extra",
            c.extra_networks
                .iter()
                .map(|n| format!("{} ({} on eth{})", n.network, n.ip, n.idx))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if !c.net_aliases.is_empty() {
        d.sub("Aliases", c.net_aliases.join(", "));
    }
    // Persistence being the point of this feature, there has to be a way to
    // confirm what got saved without reading the JSON by hand.
    if let Some(hc) = &c.health {
        let probe = if !hc.exec.is_empty() {
            hc.exec
                .iter()
                .map(|w| super::remote::shell_quote(w))
                .collect::<Vec<_>>()
                .join(" ")
        } else if hc.cmd.is_empty() {
            "<image HEALTHCHECK>".to_string()
        } else {
            hc.cmd.clone()
        };
        d.sub("Health probe", probe);
        d.sub(
            "Probe policy",
            format!(
                "every {}s, timeout {}s, {} retries, {}s start period",
                hc.interval_secs, hc.timeout_secs, hc.retries, hc.start_period_secs
            ),
        );
    }
    if let Some(h) = &c.health_state {
        let when = if h.checked_unix > 0 {
            delonix_node::fmt_local_ts(h.checked_unix as u64)
        } else {
            "never".to_string()
        };
        d.sub(
            "Health",
            format!(
                "{} (last exit {}, {} consecutive failure(s), checked {when})",
                h.health, h.last_exit, h.failing_streak
            ),
        );
    }
    if !c.extra_hosts.is_empty() {
        d.sub("Extra hosts", c.extra_hosts.join(", "));
    }
    if let Some(bps) = &c.net_bps {
        d.sub(
            "Rate limit",
            format!(
                "{bps}{}",
                c.net_burst
                    .as_ref()
                    .map(|b| format!(" (burst {b})"))
                    .unwrap_or_default()
            ),
        );
    }
    d.sub(
        "Ports",
        if c.ports.is_empty() {
            "<none>".to_string()
        } else {
            fmt_ports(&c.ports)
        },
    );

    if c.mounts.is_empty() {
        d.field("Mounts", "<none>");
    } else {
        d.section("Mounts");
        for m in &c.mounts {
            // `kubectl describe pod` format: "<target> from <source> (rw)".
            d.item(format!(
                "{} from {} ({})",
                m.target,
                m.source,
                if m.readonly { "ro" } else { "rw" }
            ));
        }
    }

    d.list("Tmpfs", &c.tmpfs);
    d.list("Devices", &c.devices);
    d.list("Env", &c.env);
    // Only the NAMES of the secrets — the value is never printed (the `describe`
    // is routinely pasted into issues/chats).
    d.list("Secrets", &c.secrets);
    // What each secret's version was when this container last started, and
    // whether it has been rotated since: the process holds the old value until
    // the next start, which is exactly what an operator asks after a rotation.
    if let Some(seen) = c.annotations.get("delonix.io/secret-versions") {
        let current = delonix_state::SecretStore::open_existing(super::util::state_root())
            .ok()
            .flatten();
        let lines: Vec<String> = seen
            .split(',')
            .filter_map(|p| p.split_once('='))
            .map(|(n, v)| {
                let now = current
                    .as_ref()
                    .and_then(|s| s.load(n).ok())
                    .map(|s| s.version.max(1).to_string());
                match now {
                    Some(now) if now != v => {
                        format!("{n}: started with v{v}, now v{now} (restart to pick it up)")
                    }
                    Some(_) => format!("{n}: v{v}"),
                    None => format!("{n}: v{v} (secret no longer exists)"),
                }
            })
            .collect();
        d.list("Secret versions", &lines);
    }
    // The configs this container consumes, by NAME (the values are cleartext and
    // readable with `describe config <name>`; the container view keeps to names,
    // as it does for secrets).
    d.list("Configs", &c.configs);

    if c.labels.is_empty() {
        d.field("Labels", "<none>");
    } else {
        d.section("Labels");
        for (k, v) in &c.labels {
            d.item(format!("{k}={v}"));
        }
    }

    d.section("Security");
    d.sub("Privileged", c.privileged.to_string());
    d.sub("Read-only", c.read_only.to_string());
    d.sub("Userns", c.userns.to_string());
    d.sub_opt("Seccomp", c.seccomp.as_deref());
    d.sub_opt("AppArmor", c.apparmor.as_deref());
    if !c.cap_add.is_empty() {
        d.sub("Cap add", c.cap_add.join(", "));
    }
    if !c.cap_drop.is_empty() {
        d.sub("Cap drop", c.cap_drop.join(", "));
    }

    d.field(
        "Restart policy",
        c.restart_policy.as_deref().unwrap_or("no"),
    );
    d.field_opt("Log driver", c.log_driver.as_deref());
    d.print();
}

/// Arguments for `container update`, grouped (clippy would complain about the list).
#[derive(Default)]
pub(crate) struct UpdateOpts {
    pub(crate) publish_add: Vec<String>,
    pub(crate) publish_rm: Vec<String>,
    pub(crate) volume_add: Vec<String>,
    pub(crate) volume_rm: Vec<String>,
    pub(crate) net_rate: Option<String>,
    pub(crate) net_burst: Option<String>,
    pub(crate) net_rate_clear: bool,
    pub(crate) memory: Option<String>,
    pub(crate) cpus: Option<String>,
}

impl UpdateOpts {
    fn is_empty(&self) -> bool {
        self.publish_add.is_empty()
            && self.publish_rm.is_empty()
            && self.volume_add.is_empty()
            && self.volume_rm.is_empty()
            && self.net_rate.is_none()
            && !self.net_rate_clear
            && self.memory.is_none()
            && self.cpus.is_none()
    }

    /// `--net-burst` alone: a burst without a rate configures nothing.
    ///
    /// It is NOT counted in `is_empty` on purpose — it is not a change by
    /// itself. But answering it with «nothing to do: pass at least one change»
    /// tells someone who DID pass a flag that they passed none, and the list of
    /// suggestions did not even mention `--net-burst`. `run` already answers
    /// this exact case to the point; the two should say the same thing.
    fn burst_without_rate(&self) -> bool {
        self.net_burst.is_some() && self.net_rate.is_none()
    }
}

/// Next free interface index for an additional network. `eth0` is always the
/// primary network, so the extras start at 1 — and we reuse holes left by a
/// `network disconnect` instead of always counting upward.
fn next_extra_idx(c: &Container) -> u32 {
    (1u32..)
        .find(|i| !c.extra_networks.iter().any(|n| n.idx == *i))
        .unwrap_or(1)
}

/// `network connect` — hot-attach a RUNNING container to an additional
/// network (multi-homing), keeping its primary network untouched.
///
/// Moved out of `container update --net-connect` (CLI Sprint 5): this is
/// Docker's own verb and argument order for network topology, kept separate
/// from `container update`'s ports/volumes/limits — which stay there because
/// Docker cannot reconfigure THOSE hot at all, so there is no upstream verb
/// to align with.
pub(crate) fn cmd_network_connect(store: &Store, id: &str, network: &str) -> Result<()> {
    let mut c = find(store, id)?;
    runtime::reconcile_status(&mut c);
    if !matches!(c.status, Status::Running | Status::Paused) {
        return Err(Error::Invalid(super::po::tf(
            "container '{name}' is not running ({status}) — connecting a network acts on the LIVE \
             process. Start it with `delonix container start {name}` first.",
            &[("name", &c.name), ("status", &c.status.to_string())],
        )));
    }
    if c.network.is_none() {
        return Err(Error::Invalid(super::po::tf(
            "'{name}' runs on the slirp-per-container path (--net host/none), which has no \
             holder-managed netns — connecting an additional network is only possible for \
             a container created with `--net <network>`",
            &[("name", &c.name)],
        )));
    }
    if c.extra_networks.iter().any(|n| n.network == network)
        || c.network.as_deref() == Some(network)
    {
        return Err(Error::Invalid(format!(
            "'{}' is already attached to network '{network}'",
            c.name
        )));
    }
    let idx = next_extra_idx(&c);
    let (ifname, ip) = infra::attach_extra_container(&c.id, idx, network, &c.namespace)?;
    let en = delonix_compute::ExtraNet {
        network: network.to_string(),
        ip: ip.clone(),
        idx,
    };
    c = store.update(&c.id, |cur| {
        cur.extra_networks.push(en.clone());
        true
    })?;
    // The firewall has to be re-applied so the NEW IP is governed too — without this
    // the container gains an address that no `ingress`/`egress`/`Dependency` rule
    // reaches, which is exactly how a `policy deny` container stayed reachable over a
    // second network. `firewall_to_enforce`, not the record: a container outside
    // `default` whose record has no firewall still owes its namespace isolation.
    // A failure UNDOES the attach and fails the command: the new address was
    // reachable from every namespace, and a warning with rc=0 does not say that
    // (NaaS S1 review, A2).
    if let Some(fw) = firewall_to_enforce(&c) {
        if let Err(e) = apply_firewall_everywhere(&c, &fw) {
            infra::detach_extra_container(&c.id, idx, &ip);
            let _ = store.update(&c.id, |cur| {
                let before = cur.extra_networks.len();
                cur.extra_networks.retain(|x| x.network != network);
                cur.extra_networks.len() != before
            });
            return Err(e);
        }
    }
    println!(
        "{}: attached to network {network} — {ip} on {ifname}",
        c.name
    );
    Ok(())
}

/// `network disconnect` — the inverse of [`cmd_network_connect`]. Refuses a
/// network the container is not actually attached to as an EXTRA one — the
/// primary network (`c.network`) never shows up in `extra_networks`, so
/// naming it here lands in that same refusal, not a special case: it only
/// goes away with the container itself.
pub(crate) fn cmd_network_disconnect(store: &Store, id: &str, network: &str) -> Result<()> {
    let mut c = find(store, id)?;
    runtime::reconcile_status(&mut c);
    if !matches!(c.status, Status::Running | Status::Paused) {
        return Err(Error::Invalid(super::po::tf(
            "container '{name}' is not running ({status}) — disconnecting a network acts on the \
             LIVE process. Start it with `delonix container start {name}` first.",
            &[("name", &c.name), ("status", &c.status.to_string())],
        )));
    }
    let Some(en) = c
        .extra_networks
        .iter()
        .find(|n| n.network == network)
        .cloned()
    else {
        return Err(Error::Invalid(format!(
            "container '{}' is not attached to the extra network '{network}'",
            c.name
        )));
    };
    infra::detach_extra_container(&c.id, en.idx, &en.ip);
    c = store.update(&c.id, |cur| {
        let before = cur.extra_networks.len();
        cur.extra_networks.retain(|x| x.network != network);
        cur.extra_networks.len() != before
    })?;
    // Re-apply so the released IP loses its jumps: IPAM will hand that address to
    // another container, which must not inherit this one's firewall. The detach
    // cannot be undone at this point, so a failure is reported as a failure (A2).
    if let Some(fw) = firewall_to_enforce(&c) {
        apply_firewall_everywhere(&c, &fw)?;
    }
    println!(
        "{}: detached from network {network} (eth{})",
        c.name, en.idx
    );
    Ok(())
}

/// `container update` — HOT reconfiguration of a running container.
///
/// The operation order is deliberate: **removals before additions**. A
/// `--publish-rm 8080 --publish-add 8080:9000` in a single command has to work
/// (it's the obvious use case: "move this port to another target"); in the
/// reverse order, the add would collide with the port the rm was about to free.
///
/// Each operation persists to the registry AS SOON AS the dataplane confirms, one
/// by one, and not in a final `update`: if the third fails, the first two are
/// ALREADY applied in fact in the kernel — a record written only at the end would
/// lie about the real state. So there's no transactionality nor rollback; it
/// fails fast and whatever went through stays (same semantics as `stack apply`).
fn cmd_update(store: &Store, id: &str, mut o: UpdateOpts) -> Result<()> {
    // Before anything is written, so the record keeps a number and never the word.
    o.cpus = o.cpus.map(|v| runtime::resolve_cpus(Some(&v)));
    // Checked BEFORE `is_empty`: someone who passed `--net-burst` alone did pass
    // a flag, and «pass at least one change» would be answering a question they
    // did not ask. Same sentence `run` gives for the same mistake.
    if o.burst_without_rate() {
        return Err(Error::Invalid(
            "--net-burst only makes sense together with --net-rate".into(),
        ));
    }
    if o.is_empty() {
        return Err(Error::Invalid("nothing to do: pass at least one change (--publish-add/--publish-rm/--volume-add/--volume-rm/--net-rate/--net-rate-clear/--memory/--cpus) — for network topology, see `network connect`/`network disconnect`".into()));
    }
    if let Some(m) = &o.memory {
        runtime::check_memory_floor(m)?;
    }
    let mut c = find(store, id)?;
    runtime::reconcile_status(&mut c);
    if !matches!(c.status, Status::Running | Status::Paused) {
        return Err(Error::Invalid(super::po::tf(
            "container '{name}' is not running ({status}) — the hot update acts on the LIVE \
             process. Start it with `delonix container start {name}` first.",
            &[("name", &c.name), ("status", &c.status.to_string())],
        )));
    }

    // --- removals first (see doc-comment) ---
    for hp in &o.publish_rm {
        unpublish_live(store, &mut c, hp)?;
    }
    for target in &o.volume_rm {
        runtime::unmount_live(&c, target)?;
        let t = target.clone();
        c = store.update(&c.id, |cur| {
            let before = cur.mounts.len();
            cur.mounts.retain(|m| m.target != t);
            cur.mounts.len() != before
        })?;
        println!("{}: volume {target} hot-unmounted", c.name);
    }
    // --- additions ---
    // Ranges expand here too, so `update --publish-add 8000-8002:9000-9002` behaves
    // exactly like the same range on `run` — a flag that works in one place and not
    // the other is worse than one that exists nowhere.
    for spec in &o.publish_add {
        for one in delonix_sdn::expand_publish_range(spec)? {
            publish_live(store, &mut c, &one)?;
        }
    }
    // A hot-added host path is a bind mount like `run -v /…`, judged by the
    // same `workloadSecurity` rule — the CLI gate found `update --volume-add
    // /etc:/x` reading the host's files on a baseline node. Asked only when a
    // host path is named, so a named volume logs no admission event. The
    // image is not part of the question: an update does not pull anything.
    if !delonix_security::admission::host_path_sources(&o.volume_add).is_empty() {
        super::policy::enforce(
            &super::util::state_root(),
            &c.name,
            &super::policy::Request {
                image: None,
                ..super::policy::Request::container("", false, false).with_hardening(
                    super::policy::ContainerHardening {
                        volumes: &o.volume_add,
                        ..Default::default()
                    },
                )
            },
        )?;
    }
    for spec in &o.volume_add {
        let mounts = delonix_compute::ports::WorkloadVolumes::resolve_mounts(
            &delonix_volume::HostVolumes {
                root: super::util::state_root(),
                own_only: delonix_volume::own_namespace_only(),
            },
            std::slice::from_ref(spec),
            &c.namespace,
        )?;
        for m in mounts {
            if c.mounts.iter().any(|x| x.target == m.target) {
                return Err(Error::Invalid(format!(
                    "a volume is already mounted at {} — unmount it first (--volume-rm {})",
                    m.target, m.target
                )));
            }
            // The guard above only knows the mounts this engine RECORDED. The
            // ones `setup_rootfs` makes itself — a privileged container's
            // `/sys` and the `cgroup2` under it — are not in that list, so a
            // `--volume-add /sys/fs/bpf:/sys/fs/bpf` reaches `mount_live` with
            // the engine's own bpffs already at the target. It says which of
            // the two happened; nothing is recorded when nothing was stacked,
            // or the matching `--volume-rm` would detach the ENGINE's mount
            // and leave the container without a path it never asked to lose.
            if runtime::mount_live(&c, &m)? == runtime::LiveMount::AlreadyPresent {
                println!(
                    "{}: {} is already mounted at {} by the engine — nothing to stack{}",
                    c.name,
                    m.source,
                    m.target,
                    if m.readonly || m.propagation.is_some() {
                        " (the requested flags were applied to it)"
                    } else {
                        ""
                    }
                );
                continue;
            }
            let mm = m.clone();
            c = store.update(&c.id, |cur| {
                cur.mounts.push(mm.clone());
                true
            })?;
            println!(
                "{}: {} hot-mounted at {} ({})",
                c.name,
                m.source,
                m.target,
                if m.readonly { "ro" } else { "rw" }
            );
        }
    }
    // --- bandwidth cap ---
    if o.net_rate_clear {
        infra::clear_net_rate(&c.id);
        c = store.update(&c.id, |cur| {
            cur.net_bps = None;
            cur.net_burst = None;
            true
        })?;
        println!("{}: bandwidth limit removed", c.name);
    }
    if let Some(rate) = &o.net_rate {
        if c.network.is_none() {
            return Err(Error::Invalid(super::po::tf(
                "'{name}' runs on the slirp-per-container path (--net host/none) — shaping is \
                 done on the ingress-side veth, which only exists for containers created with \
                 `--net <network>`",
                &[("name", &c.name)],
            )));
        }
        // The SAME parser `run` uses (`cmd_run`'s `--net-bps` path). It used to
        // be a private pair here, and the two had DRIFTED: this one read the
        // burst in decimal (`32kb` = 32 000) and `run` in binary (32 768), so
        // the same flag written the same way programmed a different bucket
        // depending on which command applied it. It also accepted a burst of
        // zero, which `run` refuses. One flag, one meaning.
        let parsed = delonix_sdn::parse_net_rate(rate, o.net_burst.as_deref())?;
        infra::set_net_rate(&c.id, parsed.rate_bit, parsed.burst_bytes)?;
        // Persist what the OPERATOR wrote, and `None` when they wrote nothing —
        // symmetric with `run`. Storing the computed number instead made the two
        // paths read differently for the same effective setting: `run` showed
        // `Rate limit: 10mbit` and `update` showed `10mbit (burst 125000)`, an
        // unitless number where the old default at least said `32kb`. Same
        // bucket in the kernel, two stories in `describe` — in the very commit
        // whose thesis is «one flag, one meaning».
        let burst_s = o.net_burst.clone();
        let (r, b) = (rate.clone(), burst_s.clone());
        store.update(&c.id, |cur| {
            cur.net_bps = Some(r.clone());
            cur.net_burst = b.clone();
            true
        })?;
        // What is REPORTED is the burst actually programmed — echoed verbatim
        // when the operator gave one, and formatted with a unit when it was
        // derived. A bare `125000` reads like a setting nobody chose.
        let burst_show = burst_s
            .clone()
            .unwrap_or_else(|| super::output::fmt_size(parsed.burst_bytes));
        println!(
            "{}",
            super::po::tf(
                "{name}: bandwidth limited to {rate} (burst {burst_s})",
                &[("name", &c.name), ("rate", rate), ("burst_s", &burst_show)],
            )
        );
    }

    // --- memory/CPU limits ---
    if o.memory.is_some() || o.cpus.is_some() {
        let applied = runtime::update_limits(&c, o.memory.as_deref(), o.cpus.as_deref())?;
        let (m, cp) = (o.memory.clone(), o.cpus.clone());
        store.update(&c.id, |cur| {
            if let Some(m) = &m {
                cur.memory_max = m.clone();
            }
            if let Some(cp) = &cp {
                cur.cpus = cp.clone();
            }
            true
        })?;
        // **The three cases say three different things.** They used to say the
        // same one, and the worst of them: «updated» over a running container
        // where nothing was written, with the record already persisted — so the
        // following `describe` confirmed a limit the kernel does not know.
        let (memory, cpus) = (
            o.memory.as_deref().unwrap_or("unchanged"),
            o.cpus.as_deref().unwrap_or("unchanged"),
        );
        match applied {
            runtime::LimitUpdate::Applied => println!(
                "{}",
                super::po::tf(
                    "{name}: resource limits updated (memory={memory}, cpus={cpus})",
                    &[("name", &c.name), ("memory", memory), ("cpus", cpus)],
                )
            ),
            runtime::LimitUpdate::Deferred => println!(
                "{}",
                super::po::tf(
                    "{name}: recorded (memory={memory}, cpus={cpus}) — the container is \
                     stopped; they apply on the next `start`",
                    &[("name", &c.name), ("memory", memory), ("cpus", cpus)],
                )
            ),
            // Not an error — the record WAS updated and the next `start` applies
            // it. But this is not called «updated». And the message does NOT name
            // a cause: the obvious hypothesis (missing delegation) was measured and
            // is wrong — without delegation the write is attempted and fails with
            // `Permission denied`, which is already honest. Here the cgroup does
            // not exist at all, typically because the container is dying. Asserting
            // «configure delegation» would send the user to fix what is not broken.
            // **Returns an ERROR, and the reason is `converge`.** The first version
            // only printed to stderr and returned `Ok(())` — but the `store.update`
            // above already persisted the value, and `stack apply`'s
            // `container::converge` delegates to this same path. Result: the apply
            // stamped `last-applied`, the following `stack plan --detailed-exitcode`
            // answered 0, and the CI drift gate stayed green over a containment
            // barrier the kernel does not know. Caught on the `delonix-runtime-sec`
            // pass over this series.
            //
            // The record STAYS updated on purpose (the next `start` rebuilds the
            // cgroup from it and the limit then takes effect); what cannot happen
            // is the command claiming it is done.
            runtime::LimitUpdate::NotEnforced => {
                return Err(delonix_model::Error::Invalid(super::po::tf(
                    "{name}: recorded (memory={memory}, cpus={cpus}) but NOT enforced — \
                     the container is running and its cgroup no longer exists, so there \
                     was nowhere to write them. Check it is still healthy (`delonix \
                     container ps -a`); the limits apply on the next `start`.",
                    &[("name", &c.name), ("memory", memory), ("cpus", cpus)],
                )));
            }
        }
    }
    Ok(())
}

/// Whether a container's ports are published on the shared ingress: a custom
/// network's are, and so are a pod member's. A member's record has no `network`
/// (membership is the `pod` field), so asking only about `network` sent it down
/// the per-container slirp path it does not have — `--publish-add` was refused
/// with «created without `-p` and without `--net`», which was not the reason.
fn on_ingress(c: &Container) -> bool {
    c.network.is_some() || c.pod.is_some()
}

/// The address the ingress forwards a container's ports to. A pod member's is
/// the pod's netns address, which its record deliberately does not carry.
fn ingress_address(c: &Container) -> Result<String> {
    if let Some(pn) = &c.pod {
        return Ok(infra::container_ip(pn));
    }
    c.ip.clone().ok_or_else(|| {
        Error::Invalid(format!(
            "'{}' is on a custom network but has no IP in the record",
            c.name
        ))
    })
}

/// Publish a port on a LIVE container, by the right path for its network.
pub(crate) fn publish_live(store: &Store, c: &mut Container, spec: &str) -> Result<()> {
    // The bind address becomes explicit before anything else, so the dataplane and
    // the record agree and a later `start` re-publishes on the SAME address — the
    // hot-publish path is where the measured bug bit hardest, because
    // `DELONIX_PUBLISH_ADDR` lived only in the shell that ran this command.
    let spec = &delonix_sdn::normalize_publish_spec(spec)?;
    let (host_addr, hp, cp, proto) = delonix_sdn::parse_publish_addr(spec)?;
    if c.ports.iter().any(|p| {
        delonix_sdn::parse_publish(p)
            .map(|(h, _, _)| h == hp)
            .unwrap_or(false)
    }) {
        return Err(Error::Conflict(format!(
            "'{}' already publishes host port {hp} — unpublish it first (--publish-rm {hp})",
            c.name
        )));
    }
    if let Some(owner) = port_owner(store, &hp)? {
        return Err(Error::Conflict(format!(
            "port {hp} is already published by container '{owner}'"
        )));
    }
    match on_ingress(c) {
        // Custom network or pod: DNAT on the holder + hostfwd on the single slirp
        // (the ingress).
        true => {
            let ip = ingress_address(c)?;
            publish_with_retry(&ip, spec)?;
        }
        // Per-container slirp path: requests the hostfwd from ITS slirp.
        false => {
            let pid = c.pid.ok_or_else(|| Error::NotRunning(c.name.clone()))?;
            let sock = delonix_sdn::slirp_container_sock(pid);
            if !sock.exists() {
                // The slirp's api-socket is only opened when `run` carries `-p`
                // (see `slirp_attach`): a container created without ports has no
                // way to receive a hot hostfwd. An error that teaches, instead of
                // a raw "connection refused" coming from the socket.
                return Err(Error::Invalid(super::po::tf(
                    "'{name}' was created without `-p` and without `--net <network>`, so its \
                     slirp has no open api-socket — there's nowhere to publish a hot port. \
                     Publish at least one port in `run`, or use `--net <network>` (ingress \
                     always accepts hot publishes).",
                    &[("name", &c.name)],
                )));
            }
            delonix_sdn::slirp_add_hostfwd(&sock, &hp, &cp, &proto, host_addr.as_deref())?;
        }
    }
    let s = spec.to_string();
    *c = store.update(&c.id, |cur| {
        cur.ports.push(s.clone());
        true
    })?;
    println!("{}: port {hp}->{cp}/{proto} hot-published", c.name);
    Ok(())
}

/// Unpublish a host port on a LIVE container.
pub(crate) fn unpublish_live(store: &Store, c: &mut Container, host_port: &str) -> Result<()> {
    // EVERY publication on this host port, not just the first: `-p 53:53/tcp -p
    // 53:53/udp` are two records sharing one host port. Removing one record while the
    // dataplane tore down both left the record claiming a port that answered nothing.
    let hits: Vec<String> = c
        .ports
        .iter()
        .filter(|p| {
            delonix_sdn::parse_publish(p)
                .map(|(h, _, _)| h == host_port)
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    if hits.is_empty() {
        return Err(Error::Invalid(format!(
            "'{}' does not publish host port {host_port}",
            c.name
        )));
    }
    for spec in &hits {
        let proto = delonix_sdn::parse_publish(spec).map(|(_, _, pr)| pr).ok();
        match on_ingress(c) {
            true => infra::unpublish_port_proto(host_port, proto.as_deref()),
            false => {
                // Without a custom network, the hostfwd lives in the PER-container slirp —
                // which dies with it. On a stopped container there's no dataplane to clean up,
                // only the record (before: an error "container is not running" and the publish
                // stayed stuck in the record forever — a real bug report).
                if let Some(pid) = c.pid.filter(|_| c.is_live()) {
                    let sock = delonix_sdn::slirp_container_sock(pid);
                    if sock.exists() {
                        infra::slirp_remove_hostfwd_proto(&sock, host_port, proto.as_deref())?;
                    }
                }
            }
        }
    }
    *c = store.update(&c.id, |cur| {
        let before = cur.ports.len();
        cur.ports.retain(|p| !hits.contains(p));
        cur.ports.len() != before
    })?;
    println!("{}: port {host_port} hot-unpublished", c.name);
    Ok(())
}

/// Reads the cgroup v2 metric `file` of process `pid` (via `/proc/<pid>/cgroup`
/// — works whatever the delegated base where the engine placed the container).
fn cgroup_metric(pid: i32, file: &str) -> Option<String> {
    let rel = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("0::").map(str::to_string))?;
    std::fs::read_to_string(format!("/sys/fs/cgroup{}/{file}", rel.trim())).ok()
}

/// `cpu.stat` → `usage_usec` (None if the cpu controller isn't delegated).
fn cpu_usage_usec(pid: i32) -> Option<u64> {
    cgroup_metric(pid, "cpu.stat")?
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

/// Reconciles `c` and, when it changed, persists the reconciliation over the
/// record as it is NOW — never the copy `c` was read from.
///
/// `stats` wrote the whole stale copy back (`store.save`): a container started
/// between the listing and the save had its new pid replaced by the reconciled
/// «died, no pid» of the incarnation before, which is how a running process drops
/// out of the record and survives `rm -f` (#377/#378 are the same loss by other
/// writers). `update` re-reads under the lock and reconciles THAT.
///
/// The slirp of a container found dead goes here too, for the reason
/// `reconcile_with_diagnostics` gives: after this write the record has no pid,
/// and the pid was what named the slirp.
pub(crate) fn reconcile_and_persist(store: &Store, c: &mut Container) -> bool {
    let pid = c.pid;
    if !runtime::reconcile_status(c) {
        return false;
    }
    if let (Some(pid), None) = (pid, c.pid) {
        delonix_sdn::run_network::reap_own_slirp(c, pid);
    }
    *c = store
        .update(&c.id, runtime::reconcile_status)
        .unwrap_or_else(|_| c.clone());
    true
}

/// `container stats` — one sample of CPU/mem/PIDs per running container.
/// CPU% = delta of `usage_usec` over 500ms; memory from `memory.current`; with the
/// cgroup non-delegated (rootless without Delegate), it falls back to the container
/// init's VmRSS in `/proc` (only that process, marked with `~`).
pub(crate) fn cmd_stats(store: &Store, ids: &[String]) -> Result<()> {
    let mut cs: Vec<Container> = if ids.is_empty() {
        store.list()?
    } else {
        ids.iter().map(|i| find(store, i)).collect::<Result<_>>()?
    };
    let mut rows = Vec::new();
    for c in cs.iter_mut() {
        reconcile_and_persist(store, c);
        if !matches!(
            c.status,
            delonix_model::records::Status::Running | delonix_model::records::Status::Paused
        ) {
            continue;
        }
        let Some(pid) = c.pid else { continue };
        rows.push((c.name.clone(), pid, cpu_usage_usec(pid)));
    }
    if rows.is_empty() {
        println!("{}", super::po::t("(no containers running)"));
        return Ok(());
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    println!(
        "{:<20}  {:>6}  {:>12}  {:>6}",
        "NAME", "CPU%", "MEM", "PIDS"
    );
    for (name, pid, cpu0) in rows {
        let cpu = match (cpu0, cpu_usage_usec(pid)) {
            (Some(a), Some(b)) => {
                format!("{:.1}", (b.saturating_sub(a)) as f64 / 500_000.0 * 100.0)
            }
            _ => "-".into(),
        };
        let (mem, approx) =
            match cgroup_metric(pid, "memory.current").and_then(|v| v.trim().parse::<u64>().ok()) {
                Some(b) => (b, false),
                None => (
                    std::fs::read_to_string(format!("/proc/{pid}/status"))
                        .ok()
                        .and_then(|s| {
                            s.lines()
                                .find_map(|l| l.strip_prefix("VmRSS:"))
                                .and_then(|v| {
                                    v.trim().trim_end_matches(" kB").trim().parse::<u64>().ok()
                                })
                        })
                        .map(|kb| kb * 1024)
                        .unwrap_or(0),
                    true,
                ),
            };
        let pids = cgroup_metric(pid, "pids.current")
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| "-".into());
        let mem_h = if mem >= 1 << 30 {
            format!("{:.2} GiB", mem as f64 / (1u64 << 30) as f64)
        } else {
            format!("{:.1} MiB", mem as f64 / (1u64 << 20) as f64)
        };
        println!(
            "{:<20}  {:>6}  {:>12}  {:>6}",
            name,
            cpu,
            if approx { format!("~{mem_h}") } else { mem_h },
            pids
        );
    }
    Ok(())
}

/// Splits one CRI-format log line (`<rfc3339nano> stdout F <line>` — the
/// format `--log-cri` writes, see `delonix_linux::log_shim`) into
/// `(timestamp, body)`. `None` for anything that doesn't match — a raw
/// (non-CRI) log, or an odd malformed record.
fn parse_cri_log_line(line: &str) -> Option<(&str, &str)> {
    parse_cri_log_line_full(line).map(|(ts, _stream, body)| (ts, body))
}

/// Like [`parse_cri_log_line`] but also returns the STREAM field (`stdout` or
/// `stderr`) — the Docker-API logs route needs it to multiplex the two into
/// separate frames, the one thing the CLI `logs` reader throws away.
pub(crate) fn parse_cri_log_line_full(line: &str) -> Option<(&str, &str, &str)> {
    let mut parts = line.splitn(4, ' ');
    let ts = parts.next()?;
    let stream = parts.next()?;
    let _tag = parts.next()?;
    let body = parts.next().unwrap_or("");
    if ts.len() < 20 || !ts.ends_with('Z') || ts.as_bytes().get(4) != Some(&b'-') {
        return None;
    }
    Some((ts, stream, body))
}

/// Unix seconds -> the same `YYYY-MM-DDTHH:MM:SS` prefix a CRI log line's own
/// timestamp starts with — RFC3339 UTC timestamps compare lexicographically in
/// the same order as chronologically, so `--since` just needs this string
/// prefix, not a full parse back into a comparable integer. Small hand-written
/// civil-calendar conversion (mirrors `delonix_linux`'s own private
/// `rfc3339` helper) rather than a `chrono` dependency, matching this
/// project's supply-chain-minimalism rule (see AGENTS.md's "Output" section).
pub(crate) fn unix_secs_to_rfc3339_prefix(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}")
}

fn cri_format_error(name: &str) -> Error {
    Error::Invalid(format!(
        "--since/--timestamps require the container to have been run with --log-cri \
         (per-line timestamps) — '{name}' logs aren't in that format. --tail works on \
         either format, so `logs --tail N '{name}'` on its own does work"
    ))
}

/// Is this backlog in the CRI per-line-timestamp format?
///
/// The question the whole of `--tail`'s fix turns on: it is asked of the LOG,
/// not of the flags, because `--since`/`--timestamps` need a timestamp and
/// `--tail` needs only newlines. One non-record line is enough to say no —
/// a half-CRI log would make `--since` silently skip the lines it can't read.
///
/// An EMPTY log answers yes, which keeps `--timestamps` on a container that
/// has written nothing printing nothing instead of erroring, exactly as it
/// did before this split existed.
fn backlog_is_cri(buf: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buf);
    text.lines()
        .filter(|l| !l.is_empty())
        .all(|l| parse_cri_log_line(l).is_some())
}

/// The last `n` lines of a plain log, as BYTES.
///
/// A plain log is whatever the process wrote — raw bytes, not necessarily
/// valid UTF-8 — so `--tail` on one must NOT round-trip through the lossy
/// `String` the CRI path uses, or a container that printed a binary blob
/// would see it mangled by a flag that only claims to count lines.
///
/// Counts newlines from the end; a trailing newline closes the last line
/// rather than opening an empty one, and fewer than `n` lines yields the
/// whole log (what `docker logs --tail` does too).
fn tail_raw_bytes(buf: &[u8], n: usize) -> &[u8] {
    if n == 0 {
        return &[];
    }
    let body = buf.strip_suffix(b"\n").unwrap_or(buf);
    let mut seen = 0;
    for (i, b) in body.iter().enumerate().rev() {
        if *b == b'\n' {
            seen += 1;
            if seen == n {
                return &buf[i + 1..];
            }
        }
    }
    buf
}

/// `30s` / `5m` / `2h` / `3d` / `1h30m` -> seconds.
///
/// `None` for anything else, including a bare number (which `--since` reads
/// as Unix seconds instead), an unknown unit, and a trailing unitless number
/// (`1h30` is a typo, not "30 of something").
fn parse_duration(spec: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut digits = String::new();
    let mut saw_unit = false;
    for ch in spec.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        let mult: u64 = match ch {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            _ => return None,
        };
        if digits.is_empty() {
            return None;
        }
        total = total.checked_add(digits.parse::<u64>().ok()?.checked_mul(mult)?)?;
        digits.clear();
        saw_unit = true;
    }
    if !digits.is_empty() || !saw_unit {
        return None;
    }
    Some(total)
}

/// An absolute UTC instant (`2026-12-15`, `2026-12-15T10:00`,
/// `2026-12-15T10:00:00`, `2026-12-15T10:00:00.123Z`) -> the
/// `YYYY-MM-DDTHH:MM:SS` prefix [`cmd_logs`] compares against.
///
/// Omitted fields default to the start of the period, so a bare date means
/// that whole day. An out-of-range field is an ERROR, not a silent pass: a
/// lexicographic comparison against `2026-99-99` would otherwise just filter
/// the whole log away and report success.
///
/// A zone offset (`+01:00`) is refused rather than read as UTC: this file
/// deliberately carries no zone arithmetic (see
/// [`unix_secs_to_rfc3339_prefix`] on why there is no `chrono` here), and
/// shifting someone's threshold by an hour in silence is worse than telling
/// them to convert it.
///
/// `Err` carries WHICH of those it was, because the one error message for
/// all of them named the zone offset and so lied about `2026-13-01`.
fn rfc3339_threshold(spec: &str) -> std::result::Result<String, &'static str> {
    let s = spec.strip_suffix('Z').unwrap_or(spec);
    if s.len() > 10 && (s[10..].contains('+') || s[10..].contains('-')) {
        return Err(
            "carries a zone offset, and this engine does no zone arithmetic — convert it to UTC",
        );
    }
    let (date, time) = s.split_once('T').unwrap_or((s, ""));
    let mut dp = date.split('-');
    let (y, mo, d) = match (dp.next(), dp.next(), dp.next(), dp.next()) {
        (Some(y), Some(mo), Some(d), None) if y.len() == 4 && mo.len() == 2 && d.len() == 2 => {
            (y, mo, d)
        }
        _ => return Err("the date isn't `YYYY-MM-DD`"),
    };
    let (y, mo, d): (u32, u32, u32) = match (y.parse(), mo.parse(), d.parse()) {
        (Ok(y), Ok(mo), Ok(d)) => (y, mo, d),
        _ => return Err("the date isn't `YYYY-MM-DD`"),
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return Err("the month must be 01-12 and the day 01-31");
    }
    let mut hms = [0u32; 3];
    let bare = time.split('.').next().unwrap_or("");
    if !bare.is_empty() {
        let parts: Vec<&str> = bare.split(':').collect();
        if parts.len() > 3 || parts.iter().any(|p| p.len() != 2) {
            return Err("the time isn't `HH:MM` or `HH:MM:SS`");
        }
        for (i, part) in parts.iter().enumerate() {
            hms[i] = part
                .parse()
                .map_err(|_| "the time isn't `HH:MM` or `HH:MM:SS`")?;
        }
    }
    if hms[0] > 23 || hms[1] > 59 || hms[2] > 59 {
        return Err("the hour must be 00-23, the minute and second 00-59");
    }
    let (hh, mi, ss) = (hms[0], hms[1], hms[2]);
    Ok(format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mi:02}:{ss:02}"))
}

/// Every spelling `--since` takes -> the threshold prefix.
///
/// Until 2026-12-15 the flag was an `Option<u64>`, so the spelling its own
/// readers reach for first — `--since 1m`, the one `docker logs` documents —
/// died in clap with "invalid digit found in string" before this engine saw
/// it. Bare Unix seconds stay accepted: that is what used to work, and
/// scripts were written against it.
fn since_threshold(spec: &str, now: u64) -> Result<String> {
    let bad = |why: &str| {
        Error::Invalid(format!(
            "--since '{spec}': {why} — expected a duration back from now (`30s`, `5m`, \
             `2h`, `3d`, `1h30m`), a UTC instant (`2026-12-15`, `2026-12-15T10:00:00Z`) \
             or Unix seconds (`1700000000`)"
        ))
    };
    if spec.is_empty() {
        return Err(bad("empty"));
    }
    if spec.bytes().all(|b| b.is_ascii_digit()) {
        let secs: u64 = spec
            .parse()
            .map_err(|_| bad("too large for Unix seconds"))?;
        return Ok(unix_secs_to_rfc3339_prefix(secs));
    }
    // A date starts `YYYY-`; anything else is read as a duration.
    if spec.len() >= 5
        && spec.as_bytes()[4] == b'-'
        && spec[..4].bytes().all(|b| b.is_ascii_digit())
    {
        return rfc3339_threshold(spec).map_err(bad);
    }
    let secs = parse_duration(spec).ok_or_else(|| bad("not a duration"))?;
    Ok(unix_secs_to_rfc3339_prefix(now.saturating_sub(secs)))
}

pub(crate) fn cmd_logs(
    images: &ImageStore,
    store: &Store,
    id: &str,
    follow: bool,
    tail: Option<usize>,
    since: Option<&str>,
    timestamps: bool,
) -> Result<()> {
    use std::io::{Read, Seek, Write};
    let c = find(store, id)?;
    // The recorded path wins: `--log-file` puts the log elsewhere, and the
    // fallback keeps records written before this field existed readable.
    let p = c
        .log_path
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| images.root().join("containers").join(&c.id).join("log"));
    // The rotated generation first, then the live file (still open, for `-f`).
    let (mut buf, mut f) = delonix_node::container_log::read_backlog(&p)
        .map_err(|e| super::util::no_logs_hint(&c.name, &p, &e))?;
    let mut out = std::io::stdout();
    // WHICH FLAGS NEED WHAT. `--since`/`--timestamps` need a per-line
    // timestamp, which only the CRI format carries, so a plain log earns a
    // clear error. `--tail N` needs newlines only. The backlog is therefore
    // rendered by what the log IS, read here, and not by which flag was
    // asked for — a CRI log keeps being parsed (so `--tail` still strips the
    // record prefix, as it always did), while a plain log with `--tail` is
    // cut by bytes and handed over untouched.
    let needs_timestamps = since.is_some() || timestamps;
    let cri_backlog = backlog_is_cri(&buf);
    if needs_timestamps && !cri_backlog {
        return Err(cri_format_error(&c.name));
    }
    // Whether the CRI record prefix gets stripped at all: only when a flag
    // asked for a view of the log rather than the log. Plain `logs` and
    // plain `logs -f` keep writing the stored bytes through, CRI or not.
    let strip_cri = cri_backlog && (needs_timestamps || tail.is_some());
    if strip_cri {
        let text = String::from_utf8_lossy(&buf).into_owned();
        let since_prefix = since
            .map(|spec| since_threshold(spec, delonix_node::now_unix()))
            .transpose()?;
        let mut lines: Vec<(&str, &str)> = Vec::new();
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let (ts, body) = parse_cri_log_line(line).ok_or_else(|| cri_format_error(&c.name))?;
            lines.push((ts, body));
        }
        if let Some(threshold) = &since_prefix {
            lines.retain(|(ts, _)| *ts >= threshold.as_str());
        }
        if let Some(n) = tail {
            let start = lines.len().saturating_sub(n);
            lines = lines[start..].to_vec();
        }
        for (ts, body) in &lines {
            if timestamps {
                println!("{ts} {body}");
            } else {
                println!("{body}");
            }
        }
    } else if let Some(n) = tail {
        out.write_all(tail_raw_bytes(&buf, n))?;
    } else {
        out.write_all(&buf)?;
    }
    if !follow {
        return Ok(());
    }
    // `-f`: follows the appends (reopens if the file shrinks — shim rotation);
    // ends when the container stops running and there's nothing left to read.
    // `--tail`/`--since` only filter the BACKLOG above — once live, every new
    // line is shown (same as docker). `--timestamps` keeps applying, buffering
    // a trailing incomplete line across reads (a line can arrive split across
    // two appends) since it needs a full line to parse the CRI record.
    let mut pos = f.stream_position()?;
    let mut pending_line = String::new();
    loop {
        out.flush().ok();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        if len < pos {
            f = std::fs::File::open(&p)?;
            pos = 0;
        }
        if len > pos {
            f.seek(std::io::SeekFrom::Start(pos))?;
            buf.clear();
            f.read_to_end(&mut buf)?;
            pos += buf.len() as u64;
            if !strip_cri {
                out.write_all(&buf)?;
                continue;
            }
            pending_line.push_str(&String::from_utf8_lossy(&buf));
            while let Some(nl) = pending_line.find('\n') {
                let line: String = pending_line.drain(..=nl).collect();
                let line = line.trim_end_matches('\n');
                if let Some((ts, body)) = parse_cri_log_line(line) {
                    if timestamps {
                        println!("{ts} {body}");
                    } else {
                        println!("{body}");
                    }
                } else if !line.is_empty() {
                    println!("{line}");
                }
            }
            continue;
        }
        let mut c = find(store, id)?;
        let _ = runtime::reconcile_status(&mut c);
        if !matches!(
            c.status,
            delonix_model::records::Status::Running | delonix_model::records::Status::Paused
        ) {
            return Ok(());
        }
    }
}

/// `docker attach`. A container the CRI started serves its live stdio
/// (`delonix_linux::attach`), stdin included when it was created with one. Any
/// other is OUTPUT-ONLY and reuses `cmd_logs`'s follow mechanism.
pub(crate) fn cmd_attach(
    images: &ImageStore,
    store: &Store,
    id: &str,
    interactive: bool,
) -> Result<()> {
    let c = find(store, id)?;
    if interactive && !c.attach_stdin {
        return Err(Error::Invalid(
            "attach -i/--interactive: stdin forwarding isn't supported — this engine keeps no \
             live conduit to an already-started detached container's stdin (no persistent shim). \
             Use `container exec -it <id> <cmd>` for an interactive session instead."
                .into(),
        ));
    }
    if !matches!(
        c.status,
        delonix_model::records::Status::Running | delonix_model::records::Status::Paused
    ) {
        return Err(Error::NotRunning(short_id(&c.id).to_string()));
    }
    if c.attach {
        let dir = store.base().join("containers").join(&c.id);
        let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
        if delonix_linux::attach::attach(&dir, interactive, &mut out, &mut err)? {
            return Ok(());
        }
    }
    cmd_logs(images, store, id, true, None, None, false)
}

/// Handles this group's `init` (see `cmd::scaffold`).
#[allow(clippy::too_many_arguments)] // mirrors the `ContainerCmd::Init` clap variant 1:1
fn cmd_init(
    target: super::scaffold::Target,
    dir: PathBuf,
    name: Option<String>,
    image: Option<String>,
    force: bool,
    template: Option<String>,
    template_version: Option<String>,
    up: bool,
    edge: super::scaffold::EdgeArgs,
) -> Result<()> {
    let name = super::scaffold::project_name(name, &dir);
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
            edge,
        },
    )
}

// =========================== continuous health check ===========================

/// Builds the [`HealthConfig`] from the `--health-*` flags, or `None` when the
/// user asked for no monitoring at all.
///
/// The trigger is DELIBERATELY "any `--health-*` flag was given", not just
/// `--health-cmd`: an image that already declares a `HEALTHCHECK` is the common
/// case, and `--health-interval 5` on it has an obvious meaning. Requiring a
/// `--health-cmd` that merely repeats the image would be ceremony.
///
/// It is not turned on by the mere presence of a `HEALTHCHECK` in the image
/// either: monitoring costs a probe process every interval, forever, and the
/// image cannot know whether this particular run wants that.
pub(crate) fn health_opts(
    cmd: Option<String>,
    net: Option<delonix_compute::NetProbe>,
    interval: u64,
    timeout: u64,
    retries: u32,
    start_period: u64,
) -> Option<HealthConfig> {
    let d = HealthConfig::default();
    let asked = cmd.is_some()
        || net.is_some()
        || interval != d.interval_secs
        || timeout != d.timeout_secs
        || retries != d.retries
        || start_period != d.start_period_secs;
    if !asked {
        return None;
    }
    Some(HealthConfig {
        cmd: cmd.unwrap_or_default(),
        exec: Vec::new(),
        net,
        interval_secs: interval.max(1),
        timeout_secs: timeout.max(1),
        retries: retries.max(1),
        start_period_secs: start_period,
    })
}

/// Parses `--health-http`/`--health-tcp` into a [`NetProbe`], rejecting the
/// combinations that cannot mean anything: the two are mutually exclusive, and
/// neither can pair with `--health-cmd` — a container has ONE probe. `None` when
/// neither flag was given (the common case). PURE.
fn parse_health_net(
    http: Option<&str>,
    tcp: Option<u16>,
    has_cmd: bool,
) -> Result<Option<delonix_compute::NetProbe>> {
    if http.is_some() && tcp.is_some() {
        return Err(Error::Invalid(
            "--health-http and --health-tcp are mutually exclusive".into(),
        ));
    }
    if (http.is_some() || tcp.is_some()) && has_cmd {
        return Err(Error::Invalid(
            "--health-cmd cannot be combined with --health-http/--health-tcp".into(),
        ));
    }
    if let Some(port) = tcp {
        if port == 0 {
            return Err(Error::Invalid(
                "--health-tcp: port must be in 1..=65535".into(),
            ));
        }
        return Ok(Some(delonix_compute::NetProbe {
            port,
            http_path: None,
        }));
    }
    if let Some(spec) = http {
        let (port, path) = parse_http_spec(spec)?;
        return Ok(Some(delonix_compute::NetProbe {
            port,
            http_path: Some(path),
        }));
    }
    Ok(None)
}

/// Splits `--health-http`'s `[:]PORT[/path]` into `(port, path)`: the leading
/// `:` is optional sugar so it reads like an address, and a missing path means
/// `/`. PURE.
fn parse_http_spec(spec: &str) -> Result<(u16, String)> {
    let body = spec.strip_prefix(':').unwrap_or(spec);
    let (port_str, path) = match body.find('/') {
        Some(i) => (&body[..i], &body[i..]),
        None => (body, "/"),
    };
    let port = port_str
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "--health-http: '{spec}' is not [:]PORT[/path] with a port in 1..=65535"
            ))
        })?;
    Ok((port, path.to_string()))
}

/// Wraps a probe so it enforces its OWN timeout, inside the container.
///
/// The engine cannot do it from outside: `runtime::exec` blocks in `waitpid`
/// on an intermediate process, and killing that intermediate leaves the actual
/// probe running in the container's pid namespace — a leak that repeats every
/// interval, forever. Making the probe kill itself has no such hole, needs no
/// new host-side plumbing, and works in any image that already has the
/// `/bin/sh` the probe requires anyway.
///
/// The exit code survives: a probe killed by the watchdog comes back as 137
/// (128+SIGKILL), which is a failure by the same rule as any non-zero.
///
/// **And the watchdog has to be reaped, or the leak comes back as zombies.**
/// The first version fired the watchdog off as `(sleep T; kill …) &` and later
/// sent it a plain `kill`, with no `wait` anywhere. Two processes survived every
/// single probe: the subshell (killed but never waited for) and the `sleep` it
/// was blocked on (never signalled at all, orphaned to the container's PID 1).
/// Nothing reaps them, because the container's PID 1 is the workload — a
/// `sleep`, a server, anything but an init.
///
/// Measured on this engine, 2026-09-10, on a container with `--health-interval
/// 2`: **+8 zombies every 10s**, growing without bound, invisible to `container
/// top` (zombies are not in `cgroup.procs`) and visible only as `pids.current`
/// climbing in `stats`. With the engine's default `pids.max=512` that is a
/// container which stops being able to fork — in ~10 minutes at a 2s interval,
/// in under three hours at the default 30s. A health check is a thing operators
/// add to be safe; this made it a slow fuse.
///
/// That fix trapped `TERM` in the watchdog so it could kill and reap its own
/// `sleep`, and it had a race of its own, measured 2026-09-16: when the probe ends
/// FAST (`true`, a `pg_isready` that answers at once) the parent's `kill` reaches
/// the watchdog before its `trap` is installed, the signal is lost, and the probe
/// waits out the WHOLE timeout — every probe of a healthy container took
/// `--health-timeout` (30s by default), in `dash` and busybox `ash` alike. A delay
/// before the `kill` only moves the race, and a `kill -9` of the watchdog orphans
/// its `sleep` onto the container's PID 1, which is exactly the zombie above.
///
/// So there is no watchdog and no signal between shells any more. The shell that
/// started the probe polls it itself: the probe's `/proc/<pid>/stat` disappears (the
/// shell already collected it) or shows `Z`, and the loop ends; past the deadline it
/// is killed. Every process is a DIRECT child of that shell and is reaped by it —
/// the `sleep` of each tick runs in the foreground, the probe by the final `wait` —
/// so nothing is orphaned and nothing is left to a PID 1 that reaps nothing. The
/// tick is 0.1s where `sleep` takes fractions and 1s where it does not; the deadline
/// is counted in tenths either way. The exit code survives, and a killed probe comes
/// back as 137 (128+SIGKILL).
pub(crate) fn health_probe_argv(cmd: &str, timeout_secs: u64) -> Vec<String> {
    let deadline_tenths = timeout_secs.saturating_mul(10);
    let script = format!(
        "{cmd} & __p=$!; \
         __d=1; sleep 0.01 2>/dev/null || __d=10; __i=0; \
         while {{ read -r __s < /proc/$__p/stat; }} 2>/dev/null; do \
           case \"$__s\" in *') Z '*) break ;; esac; \
           if [ $__i -ge {deadline_tenths} ]; then kill -9 $__p 2>/dev/null; break; fi; \
           if [ $__d = 1 ]; then sleep 0.1; else sleep 1; fi; \
           __i=$((__i + __d)); \
         done; \
         wait $__p"
    );
    vec!["/bin/sh".to_string(), "-c".to_string(), script]
}

/// How a resolved probe runs, keeping the exec-vs-shell form the image declared.
/// The distinction is the whole point of the distroless work (review 2026-11-04):
/// an [`Exec`](ProbeKind::Exec) probe runs with NO `/bin/sh`, so an image that
/// ships none can still be health-checked.
pub(crate) enum ProbeKind {
    /// A shell command line — the container's `--health-cmd`, a compose
    /// `CMD-SHELL`, or an image `HEALTHCHECK <script>`. Run through the
    /// `/bin/sh -c` self-killing deadline script ([`health_probe_argv`]).
    Shell(String),
    /// An exec-form argv (OCI `HEALTHCHECK ["CMD", prog, …]`). Run directly, with
    /// the deadline enforced by the supervisor — no shell in the image needed.
    Exec(Vec<String>),
    /// A native HTTP/TCP probe (`--health-http`/`--health-tcp`) the ENGINE runs
    /// inside the container's netns — no shell AND no tools in the image needed.
    Net(delonix_compute::NetProbe),
}

/// The health probe for a container: its own `--health-cmd` (always a shell
/// command line), else the image's `HEALTHCHECK` — PRESERVING the exec-vs-shell
/// form the image declared. `None` when neither exists.
pub(crate) fn health_probe(images: &ImageStore, c: &Container) -> Option<ProbeKind> {
    // `--no-healthcheck`: the image's HEALTHCHECK is disabled for this
    // container, so there is no probe anywhere — the monitor loop stops and
    // `container healthcheck` reports "no probe".
    if c.no_healthcheck {
        return None;
    }
    if let Some(h) = &c.health {
        // A native HTTP/TCP probe is engine-run and needs nothing in the image —
        // it wins over the image's `HEALTHCHECK` when the operator asked for it.
        if let Some(net) = &h.net {
            return Some(ProbeKind::Net(net.clone()));
        }
        if !h.exec.is_empty() {
            return Some(ProbeKind::Exec(h.exec.clone()));
        }
        if !h.cmd.is_empty() {
            return Some(ProbeKind::Shell(h.cmd.clone()));
        }
    }
    // Resolved from the image EVERY time rather than frozen at create: a
    // rebuilt image is picked up on the next probe, and this is the same
    // resolution `--wait` and compose's `service_healthy` use.
    let argv = super::compose::image_health_argv(images, &c.image)?;
    // `image_health_argv` already returns `["/bin/sh","-c",<script>]` for the
    // shell form; anything else is the exec-form vector, kept verbatim.
    if argv.len() == 3 && argv[0] == "/bin/sh" && argv[1] == "-c" {
        Some(ProbeKind::Shell(argv[2].clone()))
    } else {
        Some(ProbeKind::Exec(argv))
    }
}

/// Runs a resolved probe once and returns its exit code, enforcing `timeout_secs`
/// either way. The shell form carries the deadline INSIDE its `/bin/sh -c` script
/// (it may fork — see [`health_probe_argv`]); the exec form hands the deadline to
/// the supervisor, which kills and reaps the single probe process directly — no
/// `/bin/sh` required, so a distroless image is health-checkable. A probe that
/// cannot be spawned at all comes back as -1 (treated as a failure).
fn run_probe(c: &Container, probe: &ProbeKind, timeout_secs: u64) -> i32 {
    match probe {
        ProbeKind::Shell(cmd) => {
            let argv = health_probe_argv(cmd, timeout_secs);
            runtime::exec(c, &argv, false).unwrap_or(-1)
        }
        ProbeKind::Exec(argv) => {
            let overrides = runtime::ExecOverrides {
                timeout_secs: Some(timeout_secs),
                ..Default::default()
            };
            runtime::exec_with(c, argv, false, &overrides).unwrap_or(-1)
        }
        ProbeKind::Net(net) => {
            runtime::health_probe_net(c, net.port, net.http_path.as_deref(), timeout_secs)
                .unwrap_or(-1)
        }
    }
}

/// Applies one probe result to the state machine. **Pure** — the whole of the
/// `starting`/`retries` semantics is tested here, with no container involved.
///
/// `age_secs` is how long the container has been up, which is what decides
/// whether we are still inside the start period. Docker's rule: a failure in
/// the grace window keeps the container `starting`, but a SUCCESS promotes it
/// to `healthy` immediately — the window is a licence to fail, not a delay.
pub(crate) fn apply_probe(
    prev: Option<&HealthState>,
    cfg: &HealthConfig,
    exit: i32,
    age_secs: u64,
    now_unix: i64,
) -> HealthState {
    let streak = if exit == 0 {
        0
    } else {
        prev.map(|p| p.failing_streak).unwrap_or(0) + 1
    };
    let health = if exit == 0 {
        Health::Healthy
    } else if age_secs < cfg.start_period_secs || streak < cfg.retries {
        Health::Starting
    } else {
        Health::Unhealthy
    };
    HealthState {
        health,
        failing_streak: streak,
        last_exit: exit,
        checked_unix: now_unix,
    }
}

/// Discards a container's on-disk state when `cmd_run` returns before handing the
/// container to `launch::start` — see [`discard_unstarted`] for why the record guards it.
struct UnstartedGuard<'a> {
    images: &'a ImageStore,
    store: &'a Store,
    id: &'a str,
    armed: bool,
}

impl Drop for UnstartedGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            discard_unstarted(self.images, self.store, self.id);
        }
    }
}

/// Removes the on-disk state of a container whose start FAILED before any record was
/// published — the overlay (`merged`/`upper`/`work`) and the log of an init that died.
///
/// Nothing else would: `container rm` and `system prune` find containers through their
/// records, and a start that failed never wrote one, so the directory was orphaned on
/// every failed `run -d` (measured 2026-09-16: one per attempt). Guarded by the record:
/// if one exists, this is a real container and its state is left alone.
///
/// Only a record that DOES NOT EXIST lets it through — not a read that failed. Since
/// a failed `start` also comes here (see [`cmd_start`]), `is_ok()` would have purged
/// the rootfs of a real container whose record could not be read for a moment (an
/// I/O error, a record half-way through its rename).
fn discard_unstarted(images: &ImageStore, store: &Store, id: &str) {
    if !matches!(
        store.load(id),
        Err(delonix_state::Error::NoSuchContainer(_))
    ) {
        return;
    }
    let _ = images.unmount_rootfs(id);
    // `purge_` and not the plain removal: once the init has mounted the overlay, the
    // kernel leaves `work/work` at mode 0000, which only the mapped removal takes.
    // Measured: every `run -d` whose command failed to exec left the directory.
    purge_container_dir(images, id);
}

#[cfg(test)]
mod discard_tests {
    use super::*;

    /// The layout the engine uses: records and container directories side by side
    /// under `<root>/containers`.
    fn stores(root: &std::path::Path) -> (ImageStore, Store) {
        let images = ImageStore::open(root).unwrap();
        let store = Store::open(root.join("containers")).unwrap();
        (images, store)
    }

    fn leftover(images: &ImageStore, id: &str) -> std::path::PathBuf {
        let dir = images.container_path(id);
        std::fs::create_dir_all(dir.join("merged/proc")).unwrap();
        std::fs::write(dir.join("log"), b"").unwrap();
        dir
    }

    /// What a failed `start` leaves after `rm -f` removed its record goes (measured
    /// 2026-09-29: `log` and the overlay's mount points under `merged/`).
    #[test]
    fn a_container_with_no_record_loses_its_directory() {
        let root = tempfile::tempdir().unwrap();
        let (images, store) = stores(root.path());
        let dir = leftover(&images, "a1b2c3d4e5f60718");
        discard_unstarted(&images, &store, "a1b2c3d4e5f60718");
        assert!(!dir.exists(), "the orphaned directory is still there");
    }

    /// A container that has a record is a real one: a failed start leaves it be.
    #[test]
    fn a_container_with_a_record_keeps_its_directory() {
        let root = tempfile::tempdir().unwrap();
        let (images, store) = stores(root.path());
        let c = Container::new(
            "a1b2c3d4e5f60718".into(),
            "keep".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        store.save(&c).unwrap();
        let dir = leftover(&images, &c.id);
        discard_unstarted(&images, &store, &c.id);
        assert!(dir.exists(), "a real container's directory was purged");
    }

    /// **A `start` that is refused changes nothing.** A container still exiting
    /// after a `stop` or an `rm -f` gave up on it (DX-8101) reads `Running`, and
    /// the refused start used to clear `stopped_by_user` on its way out — the mark
    /// that keeps the `--restart` supervisor from bringing it back. This test
    /// process stands in for the init that has not exited.
    #[test]
    fn a_refused_start_keeps_the_stop_the_operator_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let (images, store) = stores(root.path());
        let me = std::process::id() as i32;
        let mut c = Container::new(
            "a1b2c3d4e5f60718".into(),
            "dying".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        c.pid = Some(me);
        c.pid_starttime = delonix_node::proc_starttime(me);
        c.status = Status::Running;
        c.stopped_by_user = true;
        store.save(&c).unwrap();
        let e = start_container(&images, &store, &c.id).unwrap_err();
        assert!(e.to_string().contains("already running"), "{e}");
        assert!(
            store.load(&c.id).unwrap().stopped_by_user,
            "a start that started nothing withdrew the requested stop"
        );
    }

    /// **`start` of a running container succeeds, and starts nothing** (e2e
    /// `semantics-start-idempotent`): Docker and Podman answer 0, delonix
    /// answered 1 «invalid argument». This test process stands in for the
    /// container's init. (Paused stays refused, as in Docker; the reconcile
    /// reads the real freezer state, so that half is measured live, not here.)
    #[test]
    fn the_start_verb_on_a_running_container_is_a_success() {
        let root = tempfile::tempdir().unwrap();
        let (images, store) = stores(root.path());
        let me = std::process::id() as i32;
        let mut c = Container::new(
            "b1c2d3e4f5a60718".into(),
            "up".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        c.pid = Some(me);
        c.pid_starttime = delonix_node::proc_starttime(me);
        c.status = Status::Running;
        c.stopped_by_user = true;
        store.save(&c).unwrap();
        start_verb(&images, &store, "up").expect("already running is not a failure");
        assert!(
            store.load(&c.id).unwrap().stopped_by_user,
            "a start that started nothing withdrew the requested stop"
        );
    }

    /// A record that cannot be READ is not a record that does not exist: purging
    /// on any load error would take the rootfs of a real container on a transient
    /// failure, now that a failed `start` comes here too.
    #[test]
    fn an_unreadable_record_keeps_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let (images, store) = stores(root.path());
        std::fs::write(
            root.path().join("containers/a1b2c3d4e5f60718.json"),
            b"{ half",
        )
        .unwrap();
        let dir = leftover(&images, "a1b2c3d4e5f60718");
        discard_unstarted(&images, &store, "a1b2c3d4e5f60718");
        assert!(dir.exists(), "purged on a read error");
    }

    fn running(pid: i32) -> Container {
        let mut c = Container::new(
            "a1b2c3d4e5f60718".into(),
            "c".into(),
            "img".into(),
            vec!["x".into()],
            "64M".into(),
        );
        c.pid = Some(pid);
        c.status = Status::Running;
        c
    }

    /// D5: a failed `fork()` (-1) must become a VISIBLE `ForkFailed(errno)`, never
    /// a silent `Armed`. This is the exact decision the `--rm` watcher makes and the
    /// bug was swallowing the -1, leaving the parent believing cleanup was scheduled.
    #[test]
    fn rm_watcher_fork_failure_is_not_silent() {
        assert_eq!(
            super::rm_watcher_outcome(-1, libc::EAGAIN),
            super::RmWatcher::ForkFailed(libc::EAGAIN)
        );
        // A real child pid on the parent side arms the watcher.
        assert_eq!(super::rm_watcher_outcome(4242, 0), super::RmWatcher::Armed);
    }

    /// D6: the crash fields a reconcile decided ONCE are copied onto the on-disk
    /// record verbatim — the `crashed_at`/`crash_reason` observed FIRST are what
    /// persist, with no second `/proc` read or `now_unix()`.
    #[test]
    fn apply_reconciled_persists_the_observed_crash_without_recomputing() {
        let live = 4242;
        let mut disk = running(live);
        // The single, already-computed reconciliation result.
        let mut observed = disk.clone();
        observed.status = Status::Crashed;
        observed.crash_reason = Some("process_gone".into());
        observed.crashed_at = Some(1234);
        observed.pid = None;

        assert!(super::apply_reconciled(&mut disk, Some(live), &observed));
        assert_eq!(disk.status, Status::Crashed);
        assert_eq!(disk.crash_reason.as_deref(), Some("process_gone"));
        // The instant observed first, carried through — not a fresh `now_unix()`.
        assert_eq!(disk.crashed_at, Some(1234));
        assert_eq!(disk.pid, None);
    }

    /// D6 race guard: between the lock-free observe and the locked write a restart
    /// gave the record a NEW live pid; a stale `Crashed` snapshot must not clobber it.
    #[test]
    fn apply_reconciled_refuses_to_clobber_a_concurrent_restart() {
        let mut disk = running(9999); // the restarted incarnation
        let mut observed = running(4242);
        observed.status = Status::Crashed;
        observed.pid = None;

        // We observed pid 4242; the on-disk record is now 9999 → abort, untouched.
        assert!(!super::apply_reconciled(&mut disk, Some(4242), &observed));
        assert_eq!(disk.status, Status::Running);
        assert_eq!(disk.pid, Some(9999));
    }

    /// D6 race guard: another reconcile already moved it off a live state; we don't
    /// double-stamp a record that is no longer Running/Paused.
    #[test]
    fn apply_reconciled_refuses_once_already_reconciled() {
        let mut disk = running(4242);
        disk.status = Status::Crashed;
        disk.pid = None;
        let mut observed = running(4242);
        observed.status = Status::Crashed;
        observed.crashed_at = Some(777);

        assert!(!super::apply_reconciled(&mut disk, Some(4242), &observed));
        assert_eq!(disk.crashed_at, None); // our snapshot did not leak in
    }
}

/// Starts the health monitor as a CHILD PROCESS of the supervisor, not a thread.
///
/// It used to be a thread, and that made two forks unsafe at once: every probe runs
/// `runtime::exec`, which `fork`s and then allocates and prints in the child, and every
/// restart has the supervisor itself `clone()` the container again — both from a process
/// with a second thread alive. glibc's `fork` resets malloc's locks but not the locks the
/// Rust standard library holds (stderr, the environment), so a probe landing while the
/// other thread held one could hang the child for good. As a separate process forked
/// while the supervisor is still single-threaded, BOTH processes stay single-threaded.
///
/// `PR_SET_PDEATHSIG` ties the monitor to the supervisor: a thread died with it for
/// free, a process has to be told. The `getppid` check closes the window where the
/// supervisor died between the `fork` and the `prctl`.
fn spawn_health_monitor(id: String, cfg: HealthConfig) {
    // SAFETY: called by the supervisor, which is single-threaded at this point; the
    // child runs only the monitor loop and leaves through `_exit`.
    let supervisor = unsafe { libc::getpid() };
    // Monitoring is an addition to the container, never a condition for it: a failed
    // fork (-1) leaves the container running with no health column, and the parent
    // (> 0) has nothing to do — the monitor lives on its own.
    // SAFETY: as above — a fork from a single-threaded process.
    if unsafe { libc::fork() } == 0 {
        // SAFETY: `prctl` with integer arguments; `getppid`/`_exit` have no
        // preconditions.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            if libc::getppid() != supervisor {
                libc::_exit(0);
            }
        }
        health_monitor_loop(id, cfg);
        // SAFETY: leaves the monitor without running the supervisor's destructors.
        unsafe { libc::_exit(0) };
    }
}

/// The monitoring loop, run by the detached container's supervisor.
///
/// **Who runs it was the design decision.** This engine is daemonless, so there
/// is nobody resident to poll. The supervisor is the honest answer: it already
/// exists, one per detached container, it already outlives the CLI, and it dies
/// with the container it watches — no fleet-wide process, no new lifecycle to
/// reason about. The cost is that a FOREGROUND container is not monitored, and
/// that is correct rather than a gap: you are looking at it.
fn health_monitor_loop(id: String, cfg: HealthConfig) {
    let Ok((images, store)) = open_stores() else {
        return;
    };
    loop {
        std::thread::sleep(std::time::Duration::from_secs(cfg.interval_secs));
        // The record disappearing (`rm`) is the signal to stop. Any other
        // error is transient (a concurrent write) and worth another round.
        let Ok(c) = store.load(&id) else {
            return;
        };
        // Not running: leave the last verdict alone rather than writing a
        // fresh "unhealthy" over a container the user stopped on purpose. The
        // supervisor's own restart loop is what brings it back, and the next
        // probe after that will speak for itself.
        if !c.is_live() {
            continue;
        }
        let Some(probe) = health_probe(&images, &c) else {
            // Asked to monitor something with no probe anywhere. Saying so once
            // and stopping beats an empty column nobody can explain.
            eprintln!("delonix: no health probe for '{}' — monitoring off", c.name);
            return;
        };
        let exit = run_probe(&c, &probe, cfg.timeout_secs);
        let age = c
            .pid_starttime
            .and_then(output::uptime_from_starttime)
            .unwrap_or(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let next = apply_probe(c.health_state.as_ref(), &cfg, exit, age, now);
        let was = c.health_state.as_ref().map(|s| s.health);
        // `Store::update` and not save: the CLI writes to this same record
        // (`rename`, `update --publish-add`) and a read-modify-write without
        // the flock loses whichever change lands second.
        let _ = store.update(&id, |cur| {
            cur.health_state = Some(next.clone());
            true
        });
        if was != Some(next.health) {
            delonix_node::events::emit(
                &super::util::state_root(),
                "container",
                "health_status",
                &c.id,
                &c.name,
                Some(&next.health.to_string()),
            );
        }
    }
}

#[cfg(test)]
mod fmt_ports_tests {
    /// A spec with a host address has TWO colons, and cutting at the first
    /// swaps the two ports around.
    ///
    /// Measured live before the fix, on a service published by compose at
    /// `127.0.0.1:19555:80`: the PORTS column said `127.0.0.1->19555:80/tcp` and
    /// `container port` said **`19555:80/tcp -> 0.0.0.0:127.0.0.1`** — an address
    /// that does not exist, in the output you read to decide whether a service is
    /// exposed. The bug was reachable from the CLI ever since `-p` started
    /// accepting a host-IP; it became visible when compose stopped refusing them.
    #[test]
    fn a_spec_with_a_host_address_does_not_swap_the_ports() {
        assert_eq!(
            super::fmt_ports(&["127.0.0.1:19555:80".to_string()]),
            "127.0.0.1:19555->80/tcp"
        );
        assert_eq!(
            super::fmt_ports(&["0.0.0.0:8080:80/udp".to_string()]),
            "0.0.0.0:8080->80/udp"
        );
    }

    /// `container port` never claims an exposure it cannot back up.
    ///
    /// The regression this locks: printing the literal `0.0.0.0` for a spec with
    /// no address, while the engine publishes on `127.0.0.1` by default. An
    /// explicit address in the spec is a fact and passes through untouched.
    #[test]
    fn published_addr_never_widens_a_loopback_bind() {
        // No address in the spec → the default the publish path actually uses.
        assert_eq!(
            super::published_addr_for_display(None),
            "127.0.0.1",
            "an absent address must not read as every interface"
        );
        // An explicit one is a fact, whatever it is.
        assert_eq!(
            super::published_addr_for_display(Some("0.0.0.0".into())),
            "0.0.0.0"
        );
        assert_eq!(
            super::published_addr_for_display(Some("192.168.1.10".into())),
            "192.168.1.10"
        );
    }

    /// The forms WITHOUT an address stay byte for byte — including the deliberate
    /// omission of `0.0.0.0`, which exists so as not to assert an exposure that
    /// depends on the publish path and on `DELONIX_PUBLISH_ADDR`.
    #[test]
    fn the_forms_without_an_address_stay_as_they_were() {
        assert_eq!(super::fmt_ports(&["8080:80".to_string()]), "8080->80/tcp");
        assert_eq!(
            super::fmt_ports(&["8080:80/udp".to_string()]),
            "8080->80/udp"
        );
        assert_eq!(super::fmt_ports(&["80".to_string()]), "80/tcp");
    }
}

#[cfg(test)]
mod unconverged_container_tests {
    use super::*;

    fn doc(spec: &str) -> ManifestDoc {
        ManifestDoc {
            api_version: "delonix.io/v1".into(),
            kind: k::CONTAINER.into(),
            metadata: super::super::manifest::Metadata {
                name: "c".into(),
                namespace: None,
                labels: Default::default(),
                annotations: Default::default(),
            },
            spec: serde_yaml::from_str(spec).unwrap(),
        }
    }

    /// The warning has to NAME what is not compared — it is the difference between
    /// an honest plan and one that says «no changes» over an `env` changed by hand.
    #[test]
    fn names_the_declared_fields_that_are_not_compared() {
        let c = unconverged_fields_condition(
            &doc("image: alpine\nenv: [A=1]\nuser: '1000'\ncapAdd: [NET_ADMIN]\n"),
            None,
        )
        .expect("a manifest with env/user/capAdd must warn");
        for expected in ["env", "user", "capAdd"] {
            assert!(
                c.message.contains(expected),
                "'{expected}' was not named: {}",
                c.message
            );
        }
    }

    /// **No COMPARED field may appear in the list** — otherwise the warning says
    /// something is not applied when it is, and would recreate a container for
    /// nothing. It is the same pair of assertions the `Vm` has, and it is what
    /// makes deriving the constant a guarantee instead of an intention.
    #[test]
    fn never_lists_a_field_that_is_compared() {
        let spec = format!(
            "{}\nenv: [A=1]\n",
            RECONCILED_CONTAINER_FIELDS
                .iter()
                .map(|f| format!("{f}: x"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let c = unconverged_fields_condition(&doc(&spec), None).expect("the env must warn");
        // Only the FIRST list (the not-applied one). The message carries both on
        // purpose — the second says what IS compared — and looking at the whole
        // sentence would make this test fail over the text that exists to help.
        let listed = c
            .message
            .split("container: ")
            .nth(1)
            .and_then(|s| s.split(" — ").next())
            .expect("the message must carry the list before the dash");
        for compared in RECONCILED_CONTAINER_FIELDS {
            assert!(
                !listed.split(", ").any(|f| f == *compared),
                "'{compared}' is compared and should not be in the list: {listed}"
            );
        }
    }

    /// A manifest that declares ONLY what is compared has nothing to warn about —
    /// and a warning that fires over a correct manifest is how people learn not to
    /// read warnings. `detach` counts as nothing to say: it is the invocation mode
    /// of whoever creates, not state a running container could have diverged on.
    #[test]
    fn a_manifest_with_only_compared_fields_does_not_warn() {
        assert!(
            unconverged_fields_condition(&doc("image: alpine\nports: ['80:80']\n"), None).is_none()
        );
        assert!(
            unconverged_fields_condition(&doc("image: alpine\ndetach: true\n"), None).is_none()
        );
        // `restart:` is the legacy spelling of `restartPolicy`, which IS compared.
        assert!(
            unconverged_fields_condition(&doc("image: alpine\nrestart: always\n"), None).is_none()
        );
    }

    /// Measured 2026-10-02: right after `stack apply --replace Container/<n>`
    /// recreated the container with the new env, the warning still said
    /// «declared but NOT applied: command, env». With the creation record the
    /// unchanged manifest has nothing to say, and an edit names only itself —
    /// and the advice names THIS container, in the form that forces a recreate.
    #[test]
    fn against_the_creation_record_only_what_changed_is_named() {
        let created = created_spec_of(&doc("image: alpine\nenv: [A=old]\ncommand: [sleep, '9']\n"))
            .expect("the flat form is recorded");
        let same = doc("image: alpine\nenv: [A=old]\ncommand: [sleep, '9']\n");
        assert!(unconverged_fields_condition(&same, Some(&created)).is_none());

        let edited = doc("image: alpine\nenv: [A=new]\ncommand: [sleep, '9']\n");
        let c = unconverged_fields_condition(&edited, Some(&created)).expect("env changed");
        assert_eq!(c.reason, "FieldsNotCompared");
        let listed = c
            .message
            .split("container: ")
            .nth(1)
            .and_then(|s| s.split(" — ").next())
            .unwrap();
        assert_eq!(listed, "env", "{}", c.message);
        assert!(
            c.message.contains("`--replace Container/c`"),
            "{}",
            c.message
        );
    }

    /// The Pod-shaped form is never recorded: its single top-level key also
    /// holds compared fields, so a live `memory` update would read as a change.
    #[test]
    fn the_pod_shaped_form_has_no_creation_record() {
        assert!(created_spec_of(&doc("containers: [{name: a, image: alpine}]\n")).is_none());
    }
}

#[cfg(test)]
mod runspec_single_builder_tests {
    /// **One builder of the engine's spawn specification, and this keeps it one.**
    ///
    /// `run` and `start` each had their own `RunSpec` literal, and a field filled
    /// in one and forgotten in the other was lost on a restart six times — the
    /// sixth time it was the container's confinement. The gate that replaced this
    /// one compared the two literals field by field; unifying them on
    /// `CliRunPorts::run_spec` found a seventh (`--net none` and `--log-file`
    /// ignored by `start`). With one builder the parity is structural, and this
    /// test only refuses a second one appearing in this module.
    #[test]
    fn container_has_one_runspec_builder() {
        // The spawn specification is built in ONE place,
        // `delonix_linux::launch_spec::run_spec`, from a `Launch`; `run` and
        // `start` both go through it. A literal here would be a second builder.
        let src = include_str!("container.rs");
        let needle = concat!("RunSpec", " {");
        let builders = src.matches(needle).count();
        assert_eq!(
            builders, 0,
            "container.rs builds the spawn specification in {builders} places — \
             build every start from a `Launch` through `launch_spec::run_spec`"
        );
    }

    #[test]
    fn container_starts_workloads_only_through_the_host_workload() {
        // `run` and `start` reach the engine through ONE `WorkloadRuntime`, the
        // adapter's `HostWorkload`. A direct call here would be a second one.
        let src = include_str!("container.rs");
        for call in [concat!("create", "_with("), concat!("run_", "supervised(")] {
            assert_eq!(
                src.matches(call).count(),
                0,
                "container.rs calls `{call}` directly — start through `with_host_workload`"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    /// `--pod <name>` is the CLI's imperative pod join (Podman parity). The flag
    /// carries the pod NAME, but the engine treats the `pod` field as the pod's
    /// NETNS name everywhere downstream — so `run_opts_from_args` must translate
    /// it (bug: the join opened a netns named after the pod, not `pod-<name>`,
    /// and died). A pod owns its network, so pairing `--pod` with an explicit
    /// `--net <network>` is refused rather than letting `--net` silently win.
    #[test]
    fn pod_flag_becomes_netns_name_and_refuses_an_explicit_net() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            args: super::RunArgs,
        }
        let parse = |argv: &[&str]| T::try_parse_from(argv).unwrap().args;

        // `--pod wp` alone → the pod's netns name, `pod-wp`.
        let joined = super::run_opts_from_args(parse(&["run", "--pod", "wp", "busybox"]), false)
            .expect("`--pod` alone is valid");
        assert_eq!(joined.pod.as_deref(), Some("pod-wp"));

        // No `--pod` → no pod membership.
        let plain = super::run_opts_from_args(parse(&["run", "busybox"]), false).unwrap();
        assert!(plain.pod.is_none());

        // `--pod` + a custom `--net` → refused (mutually exclusive).
        let clash = super::run_opts_from_args(
            parse(&["run", "--net", "mynet", "--pod", "wp", "busybox"]),
            false,
        );
        assert!(
            clash.is_err(),
            "--pod with an explicit --net <network> must be refused, not silently ignored"
        );
    }

    /// Relative bind sources are anchored to the caller's CWD before the 2nd
    /// pass (which runs elsewhere); named volumes and absolute paths are not
    /// touched, and neither is the rest of the spec (`:ro`).
    #[test]
    fn relative_binds_are_anchored_before_the_reexec() {
        let cwd = std::path::Path::new("/work/proj");
        let got = super::anchor_relative_binds(
            &[
                "./addons:/mnt/extra-addons".into(),
                "../shared:/s:ro".into(),
                "data:/var/lib/data".into(),
                "/abs:/abs".into(),
            ],
            cwd,
        );
        assert_eq!(
            got,
            vec![
                "/work/proj/./addons:/mnt/extra-addons".to_string(),
                "/work/proj/../shared:/s:ro".into(),
                "data:/var/lib/data".into(),
                "/abs:/abs".into(),
            ]
        );
        let nf = super::netns_start_error("od20-net", Some(4)).to_string();
        assert!(nf.starts_with("no such resource"), "{nf}");
    }

    /// A failed 2nd pass keeps the class the inner process decided, names the
    /// network the user wrote, and never prints a Rust `Option` at them.
    #[test]
    fn a_failed_netns_start_keeps_the_inner_class() {
        use delonix_model::exitcode as x;
        let e = super::netns_start_error("myodoo-net", Some(x::UNAVAILABLE));
        assert_eq!(x::for_error(&e), x::UNAVAILABLE);
        let text = e.to_string();
        assert!(text.contains("'myodoo-net'"), "{text}");
        assert!(!text.contains("Some("), "{text}");
        for code in [
            x::NOT_FOUND,
            x::NOT_RUNNING,
            x::CONFLICT,
            x::NO_PERMISSION,
            x::TIMEOUT,
        ] {
            assert_eq!(
                x::for_error(&super::netns_start_error("n", Some(code))),
                code
            );
        }
        assert_eq!(
            x::for_error(&super::netns_start_error("n", Some(42))),
            x::GENERIC
        );
        assert!(super::netns_start_error("n", None)
            .to_string()
            .contains("exit signal"));
    }

    /// `--env-file0`: byte-exact values (multi-line, `=` inside the value),
    /// before `-e` (which wins), and an entry without `KEY=` is refused rather
    /// than silently dropped.
    #[test]
    fn env_file0_reads_exact_entries_and_dash_e_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a.env0");
        std::fs::write(&f, b"A=1\0CERT=x\n  y=z\0").unwrap();
        let fs = vec![f.to_string_lossy().into_owned()];
        let got = super::with_env_file0(&fs, vec!["A=2".into()]).unwrap();
        assert_eq!(got, ["A=1", "CERT=x\n  y=z", "A=2"]);
        std::fs::write(&f, b"NOEQUALS\0").unwrap();
        assert!(super::with_env_file0(&fs, vec![]).is_err());
    }

    /// **The contract of the whole reconciler**: an unchanged manifest must
    /// produce ZERO differences. Both sides of the diff are normalized by
    /// separate functions, and the moment one of them drifts, every plan starts
    /// reporting phantom drift — a plan that always says «changed» is worth less
    /// than no plan at all.
    ///
    /// So this test builds the record the way `cmd_run` builds it for exactly
    /// the compared fields and asserts the two maps are equal. It fails if
    /// either side changes alone, which is the point.
    #[test]
    fn unchanged_manifest_produces_no_difference_at_all() {
        let spec = super::ContainerSpec {
            image: "nginx:1.27".into(),
            ports: vec!["8080:80".into()],
            volumes: vec!["dados:/var/lib".into()],
            memory: Some("512M".into()),
            cpus: Some("0.5".into()),
            privileged: false,
            restart: "always".into(),
            network: "interna".into(),
            hostname: Some("web".into()),
            ..serde_yaml::from_str::<super::ContainerSpec>("image: nginx:1.27").unwrap()
        };

        let mut c = delonix_compute::Container::new(
            "id".into(),
            "web".into(),
            "nginx:1.27".into(),
            vec!["nginx".into()],
            "512M".into(), // `cmd_run`: eff_memory = memory.unwrap_or("max")
        );
        c.ports = vec!["8080:80".into()];
        c.cpus = "0.5".into();
        c.privileged = false;
        c.restart_policy = Some("always".into());
        c.net_mode = Some("interna".into());
        c.network = Some("interna".into());
        c.hostname = Some("web".into());
        let root = std::path::Path::new("/var/lib/delonix/volumes");
        c.mounts = vec![delonix_compute::Mount {
            source: root.join("dados/_data").to_string_lossy().into_owned(),
            target: "/var/lib".into(),
            readonly: false,
            propagation: None,
            optional: false,
        }];

        let desired = super::desired_container_fields(&spec);
        let actual = super::actual_container_fields(&c, root);
        assert_eq!(
            desired, actual,
            "unchanged manifest must diff to nothing\n desired={desired:#?}\n actual={actual:#?}"
        );
        // And the set really is the documented one — a field added to one map
        // and not the other would show up here before it shows up as drift.
        let keys: Vec<&str> = desired.keys().map(String::as_str).collect();
        for k in &keys {
            assert!(
                super::RECONCILED_CONTAINER_FIELDS.contains(k),
                "{k} is compared but undocumented"
            );
        }
    }

    /// ADR-0048 D4: a declared login is compared, stamped on the record by the
    /// same encoding, and converges hot. A block on one side only would be a
    /// change the reconciler never makes, or drift on every plan.
    #[test]
    fn a_declared_login_is_compared_stamped_and_hot() {
        let spec: super::ContainerSpec = serde_yaml::from_str(
            "image: grafana/grafana:11\ncredentials:\n  user: admin\n  password: { secret: grafana-admin, key: password }\n",
        )
        .unwrap();
        let desired = super::desired_container_fields(&spec);
        let raw = desired
            .get(super::super::credentials::FIELD)
            .expect("a declared login is part of the plan")
            .clone();
        let mut c = delonix_compute::Container::new(
            "id".into(),
            "g".into(),
            "grafana/grafana:11".into(),
            vec![],
            "512M".into(),
        );
        super::super::credentials::record(&mut c.annotations, &desired);
        let root = std::path::Path::new("/var/lib/delonix/volumes");
        let actual = super::actual_container_fields(&c, root);
        assert_eq!(actual.get(super::super::credentials::FIELD), Some(&raw));
        assert!(super::RECONCILED_CONTAINER_FIELDS.contains(&"credentials"));
        assert!(
            delonix_stack::reconcile::hot_fields_for(super::k::CONTAINER).contains(&"credentials"),
            "a login change must not plan a Replace"
        );
        // A block that names no login is refused where the spec is read.
        let doc: super::ManifestDoc = serde_yaml::from_str(
            "apiVersion: compute.delonix.io/v1alpha1\nkind: Container\nmetadata: {name: g}\nspec:\n  image: alpine\n  credentials: { note: hi }\n",
        )
        .unwrap();
        assert!(super::container_spec_of(&doc).is_err());
    }

    /// A named volume must render back to the NAME the manifest used, never to
    /// the `_data` path — otherwise every container with a volume looks changed.
    /// A bind keeps its host path. `resolve_spec` cannot be used for this
    /// direction: it CREATES the volume, and computing a plan must not create
    /// anything.
    #[test]
    fn mount_to_spec_returns_the_volume_name_and_a_bind_path() {
        let root = std::path::Path::new("/var/lib/delonix/volumes");
        let named = delonix_compute::Mount {
            source: "/var/lib/delonix/volumes/dados/_data".into(),
            target: "/var/lib".into(),
            readonly: false,
            propagation: None,
            optional: false,
        };
        assert_eq!(super::mount_to_spec(&named, root), "dados:/var/lib");
        let ro = delonix_compute::Mount {
            readonly: true,
            ..named.clone()
        };
        assert_eq!(super::mount_to_spec(&ro, root), "dados:/var/lib:ro");
        let bind = delonix_compute::Mount {
            source: "/etc/nginx".into(),
            target: "/etc/nginx".into(),
            readonly: true,
            propagation: None,
            optional: false,
        };
        assert_eq!(
            super::mount_to_spec(&bind, root),
            "/etc/nginx:/etc/nginx:ro"
        );
        // A bind that merely SITS under the volumes root is not a named volume:
        // only the exact `<name>/_data` shape is.
        let deep = delonix_compute::Mount {
            source: "/var/lib/delonix/volumes/dados/_data/sub".into(),
            target: "/x".into(),
            readonly: false,
            propagation: None,
            optional: false,
        };
        assert_eq!(
            super::mount_to_spec(&deep, root),
            "/var/lib/delonix/volumes/dados/_data/sub:/x"
        );
    }

    /// REGRESSION: a host port held by a process this engine has never heard of
    /// (not a delonix container, so `port_owner` says `None`; not a privilege
    /// question either, so `can_bind_host_port` says `true`) used to sail
    /// through `cmd_run`'s whole preflight silently and only blow up deep inside
    /// the slirp handshake — measured as a 15s+ hang on `delonix container run -d
    /// -p 8080:8080 <image>` against a host process already listening on :8080.
    /// `host_port_conflict_error` is the check that closes that gap: it must
    /// fire the instant the port is taken, and clear the instant it's freed.
    #[test]
    fn host_port_conflict_error_names_a_foreign_holder_and_clears_once_freed() {
        use std::net::TcpListener;
        let held = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = held.local_addr().unwrap().port();
        let hp = port.to_string();

        let err = super::host_port_conflict_error(&hp, "80", None, "tcp")
            .expect("a real listener holds this port right now");
        let msg = err.to_string();
        assert!(
            msg.contains("already in use on the host") && msg.contains(&hp),
            "expected a busy-port diagnosis naming port {hp}, got: {msg}"
        );
        // Ready-to-copy alternative, same convention as the sibling errors above.
        assert!(msg.contains(&(port as u32 + 10000).to_string()), "{msg}");

        drop(held);
        // The ephemeral port is back in the kernel's pool the moment it is dropped,
        // and the test battery runs in parallel: another test may be handed this very
        // port before the next line (measured — a full `cargo test --workspace` failed
        // here once while five isolated runs passed). The property is «a freed port is
        // not reported busy», so it is asked a few times and must hold at least once;
        // a diagnosis that NEVER clears would still fail every attempt.
        let cleared = (0..20).any(|_| {
            let free = super::host_port_conflict_error(&hp, "80", None, "tcp").is_none();
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            free
        });
        assert!(cleared, "a freed port must not still be reported as busy");
    }

    /// REGRESSION: `container kill` returns the moment the signal is delivered,
    /// and the record is reconciled only later — so for a few seconds a
    /// container that was already gone still read as `Running` in the store, and
    /// `port_owner` named it as the holder of its published port. The next `run`
    /// republishing that port was refused ("port 18041 is already published by
    /// container '<the dead one>'"), and the way out the error offered,
    /// `container stop <the dead one>`, could not help. Measured on a
    /// `run -d --rm` container: 5/5, and on the released 0.2.1 binary.
    #[test]
    fn port_owner_does_not_let_a_dead_record_hold_a_port() {
        let tmp = tempfile::tempdir().unwrap();
        let store = delonix_state::Store::open(tmp.path()).unwrap();
        // A pid that is certainly dead: a child that already exited and was reaped.
        let dead_pid = std::process::Command::new("true")
            .spawn()
            .and_then(|mut ch| {
                let id = ch.id() as i32;
                ch.wait().map(|_| id)
            })
            .unwrap();

        let mut killed = delonix_compute::Container::new(
            "dead000000000000".into(),
            "killed".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        killed.status = delonix_model::records::Status::Running;
        killed.ports = vec!["127.0.0.1:18041:80/tcp".into()];
        killed.pid = Some(dead_pid);
        killed.pid_starttime = None;
        store.save(&killed).unwrap();
        assert_eq!(
            super::port_owner(&store, "18041").unwrap(),
            None,
            "a record left Running, whose process is gone, must not hold the port"
        );

        // The pid recycled by a live process that is NOT this container: the
        // recorded start time is what breaks the tie.
        let me = std::process::id() as i32;
        store
            .update(&killed.id, |c| {
                c.pid = Some(me);
                c.pid_starttime = Some(u64::MAX);
                true
            })
            .unwrap();
        assert_eq!(
            super::port_owner(&store, "18041").unwrap(),
            None,
            "a recycled pid must not answer for the container that recorded it"
        );

        // And the check still does its job: a container that IS live holds it.
        store
            .update(&killed.id, |c| {
                c.pid = Some(me);
                c.pid_starttime = delonix_node::proc_starttime(me);
                true
            })
            .unwrap();
        assert_eq!(
            super::port_owner(&store, "18041").unwrap(),
            Some("killed".to_string()),
            "a live container must still be named as the port's holder"
        );
    }

    /// The busy check answers about the TRANSPORT being published. It used to open
    /// a `TcpListener` whatever the spec said, which made it blind for every UDP
    /// publish — the case that matters for SIP or DNS, where the conflict then
    /// surfaced only inside the slirp as opaque `add_hostfwd` JSON.
    #[test]
    fn the_conflict_check_asks_about_the_published_transport() {
        use std::net::UdpSocket;
        let held = UdpSocket::bind("127.0.0.1:0").expect("bind an ephemeral udp port");
        let port = held.local_addr().unwrap().port();
        let hp = port.to_string();
        // A UDP publish onto a held UDP port is now caught, and the message says
        // which transport — `port 5070` alone left the reader checking the wrong one.
        let err = super::host_port_conflict_error(&hp, "5070", None, "udp")
            .expect("a real udp listener holds this port right now");
        let msg = err.to_string();
        assert!(msg.contains(&format!("{hp}/udp")), "{msg}");
        // And the TCP side of the same number is a different question. It is only
        // free if nobody else on this machine holds it, so it is asked about a
        // DIFFERENT held port each time: asking five times about one port only
        // repeats the neighbour's answer. A check that answered about UDP here
        // would fail all.
        let tcp_is_a_separate_question = (0..5).any(|_| {
            let held = UdpSocket::bind("127.0.0.1:0").expect("bind an ephemeral udp port");
            let hp = held.local_addr().unwrap().port().to_string();
            super::host_port_conflict_error(&hp, "5070", None, "tcp").is_none()
        });
        assert!(
            tcp_is_a_separate_question,
            "a held udp port must not read as a tcp conflict"
        );
    }

    /// Ports and volumes are SETS — the order in the manifest carries no
    /// meaning. Without sorting, moving a line in the YAML would be reported as
    /// a change and, because `ports` is hot but `volumes` ordering would drag in
    /// a full-list diff, it would read far more alarming than it is.
    #[test]
    fn the_order_of_ports_in_the_manifest_is_not_a_change() {
        let mk = |ports: Vec<&str>| super::ContainerSpec {
            ports: ports.into_iter().map(String::from).collect(),
            ..serde_yaml::from_str::<super::ContainerSpec>("image: nginx").unwrap()
        };
        let a = super::desired_container_fields(&mk(vec!["8080:80", "8443:443"]));
        let b = super::desired_container_fields(&mk(vec!["8443:443", "8080:80"]));
        assert_eq!(a.get("ports"), b.get("ports"));
    }

    /// The bind address is written into the record, so the two sides of the diff
    /// have to resolve it the SAME way or every container with a published port
    /// reads as drifted forever — and `ports` is a hot field whose change plans a
    /// `Replace`, which for a container means destroying and recreating it. That
    /// is the whole reason `comparable_ports` is one function and not two.
    ///
    /// Covers both directions of the compatibility question: a manifest written
    /// as `8080:80` against a record normalized by this version, and a LEGACY
    /// record (written before the address was persisted) against the same
    /// manifest.
    #[test]
    fn the_recorded_bind_address_does_not_create_eternal_drift() {
        // The engine's own default has to be the one under test; with the variable
        // set in the environment the two sides would still agree, but about `0.0.0.0`
        // — which proves the parity and not the default.
        if std::env::var_os("DELONIX_PUBLISH_ADDR").is_some() {
            return;
        }
        let spec: super::ContainerSpec = serde_yaml::from_str(
            "image: nginx
ports: [\"8080:80\"]",
        )
        .unwrap();
        let desired = super::desired_container_fields(&spec);

        let mut c = delonix_compute::Container::new(
            "cid".into(),
            "web".into(),
            "nginx".into(),
            vec![],
            super::runtime::default_memory_max(),
        );
        let tmp = tempfile::tempdir().unwrap();

        // A record written by THIS version: the address is explicit.
        c.ports = vec!["127.0.0.1:8080:80/tcp".into()];
        let fresh = super::actual_container_fields(&c, tmp.path());
        assert_eq!(
            desired.get("ports"),
            fresh.get("ports"),
            "a manifest and the record it produced must not read as drift"
        );

        // A record from BEFORE the address was persisted: still has to compare
        // equal, or upgrading the engine would report drift on every container
        // that ever published a port.
        c.ports = vec!["8080:80".into()];
        let legacy = super::actual_container_fields(&c, tmp.path());
        assert_eq!(
            desired.get("ports"),
            legacy.get("ports"),
            "a legacy record must not read as drift after the upgrade"
        );

        // And a manifest that NAMES a different address is genuine drift against a
        // loopback-bound container — the one case that must still diff, or the
        // normalization would have swallowed a real change.
        let exposto: super::ContainerSpec = serde_yaml::from_str(
            "image: nginx
ports: [\"0.0.0.0:8080:80\"]",
        )
        .unwrap();
        assert_ne!(
            super::desired_container_fields(&exposto).get("ports"),
            fresh.get("ports"),
            "widening the bind in the manifest has to be seen as a change"
        );
    }

    /// k8s `hostAliases` (one IP, N names) has to give the same result as
    /// N `--add-host`. Without this, the SAME `kind: Container` had the
    /// feature in the flat form and not in the k8s form.
    #[test]
    fn host_alias_k8s_converts_to_add_host() {
        let a = super::HostAlias {
            ip: "10.0.0.9".into(),
            hostnames: vec!["meet.local".into(), "erp.local".into()],
        };
        assert_eq!(
            a.to_add_host().unwrap(),
            vec!["meet.local:10.0.0.9", "erp.local:10.0.0.9"]
        );
        // Goes through the SAME validator — an invalid IP fails here too.
        let bad = super::HostAlias {
            ip: "not-an-ip".into(),
            hostnames: vec!["x.local".into()],
        };
        assert!(bad.to_add_host().is_err());
        // And injection too.
        let inj = super::HostAlias {
            ip: "10.0.0.9".into(),
            hostnames: vec!["a\nb 9.9.9.9 evil".into()],
        };
        assert!(inj.to_add_host().is_err());
    }

    /// The `\n` was what armed writing arbitrary content outside the
    /// rootfs (HIGH finding, proven live before this fix): it allowed
    /// injecting lines into `/etc/hosts`, and a symlink planted by the image
    /// carried them to a host path.
    #[test]
    fn parse_add_host_refuses_injection_and_requires_ip() {
        use super::parse_add_host as p;
        // The reviewer's exact exploit.
        assert!(p("x:1.2.3.4\nARBITRARY-LINE\n#").is_err());
        assert!(p("x:1.2.3.4 evil\n9.9.9.9 deb.debian.org").is_err());
        // Space = alias in the /etc/hosts format: one entry mapped N names.
        assert!(p("registry-1.docker.io deb.debian.org:10.66.66.66").is_err());
        assert!(p("a\tb:1.2.3.4").is_err());
        // The address MUST be an IP — before, whatever came in was written.
        assert!(p("name:this-is-not-an-ip").is_err());
        assert!(p("10.0.0.9:meet.local").is_err()); // swapped order
        assert!(p("noseparator").is_err());
        assert!(p(":10.0.0.1").is_err()); // empty name
                                          // Valid, including IPv6 (this is why we split on the LAST `:`).
        assert_eq!(
            p("meet.kaeso.local:10.0.0.9").unwrap(),
            ("meet.kaeso.local".into(), "10.0.0.9".into())
        );
        assert_eq!(
            p("db:2001:db8::1").unwrap(),
            ("db".into(), "2001:db8::1".into())
        );
        // The `=` form was removed: it split IPv6 silently.
        assert!(p("db=2001:db8::1").is_err());
    }

    /// #1082: a target joins as `Host` only when it really is in our netns.
    /// The test process is in its own netns, which stands in for the host; a
    /// dead pid and a record with no pid are refused, never the host.
    #[test]
    fn net_container_joins_the_host_only_when_the_target_is_in_it() {
        let mk = |pid: Option<i32>| {
            let mut c = delonix_compute::Container::new(
                "id".into(),
                "web".into(),
                "img".into(),
                vec!["sh".into()],
                "max".into(),
            );
            c.pid = pid;
            c.net_mode = Some("private".into());
            c
        };
        let me = std::process::id() as i32;
        assert!(matches!(
            super::net_join_netns(&mk(Some(me))),
            Ok(super::NetJoin::Host)
        ));
        let e = super::net_join_netns(&mk(None)).err().unwrap().to_string();
        assert!(e.contains("network namespace of its own"), "{e}");
        assert!(super::net_join_netns(&mk(Some(i32::MAX - 1))).is_err());
        assert_eq!(super::shares_our_netns(me), Some(true));
    }

    /// Network degradation has to be DISTINGUISHABLE from a deliberate
    /// choice. Before this, the three cases below all said "host".
    #[test]
    fn net_mode_display_separates_degradation_from_choice() {
        let base = |net_mode: Option<&str>, network: Option<&str>| {
            let mut c = delonix_compute::Container::new(
                "id".into(),
                "n".into(),
                "img".into(),
                vec!["sh".into()],
                "max".into(),
            );
            c.net_mode = net_mode.map(str::to_string);
            c.network = network.map(str::to_string);
            c
        };
        // Attached: shows the network.
        assert_eq!(
            super::net_mode_display(&base(Some("dev"), Some("dev"))),
            "dev"
        );
        // Deliberate choices: no alarm.
        assert_eq!(super::net_mode_display(&base(Some("host"), None)), "host");
        assert_eq!(super::net_mode_display(&base(Some("none"), None)), "none");
        // The case that was mute: asked for a network, does not have it.
        assert_eq!(
            super::net_mode_display(&base(Some("dev"), None)),
            "host (degraded: asked for 'dev')"
        );
        // Old record (without the field): does not invent intent.
        assert_eq!(super::net_mode_display(&base(None, None)), "host");
    }

    /// The supervisor is what makes the exit code of a `-d` container knowable:
    /// `waitpid` is the only source of real state and the kernel only gives it
    /// to the PARENT. Without a supervisor the CLI exited, the container was
    /// reparented to `init`, and the code died with it — `Exited (unknown)`.
    #[test]
    fn supervises_everything_detached_except_who_cannot_fork() {
        use super::should_supervise;
        // Detached, with or without a policy: supervise (the policy only decides
        // what the supervisor DOES after death, not whether it exists).
        for pol in ["", "no", "always", "on-failure:3", "unless-stopped"] {
            assert!(
                should_supervise(pol, true, true),
                "policy {pol:?} should be supervised under -d"
            );
        }
        // In the foreground the CLI IS already the parent — nothing to resolve.
        assert!(!should_supervise("always", false, true));
        // Caller that cannot fork safely (the multi-threaded docker-api server):
        // keeps the old behavior instead of risking a fork of a threaded
        // process.
        assert!(!should_supervise("", true, false));
        assert!(!should_supervise("always", true, false));
    }

    /// The ABSOLUTE I/O ceiling (`--device-read-bps` & family) — what `io.weight`
    /// does not give: alone on the machine, a weighted container still saturates
    /// the disk and starves the host's journald/store/swap.
    #[test]
    fn composes_io_max_from_the_four_flags() {
        // Read only.
        assert_eq!(
            compose_io_max(Some("10mb"), None, None, None).unwrap(),
            Some("rbps=10485760".to_string())
        );
        // All four, in the cgroup-v2 canonical order.
        assert_eq!(
            compose_io_max(Some("1m"), Some("2m"), Some("100"), Some("200")).unwrap(),
            Some("rbps=1048576 wbps=2097152 riops=100 wiops=200".to_string())
        );
        // No flag → no `io.max` line at all (not writing differs from writing
        // "max").
        assert_eq!(compose_io_max(None, None, None, None).unwrap(), None);
    }

    /// Docker syntax (`<device>:<rate>`) accepted; the device is IGNORED on
    /// purpose — a container's writes only reach the store's disk, and accepting
    /// another would be accepting an instruction the engine cannot honor.
    #[test]
    fn parse_io_rate_accepts_docker_syntax_and_ignores_the_device() {
        assert_eq!(
            parse_io_rate("/dev/sda:10mb", true).unwrap(),
            10 * 1024 * 1024
        );
        assert_eq!(parse_io_rate("10mb", true).unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_io_rate("1g", true).unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_io_rate("1024", true).unwrap(), 1024);
        assert_eq!(parse_io_rate("/dev/nvme0n1:500", false).unwrap(), 500);
    }

    /// Fail-closed on input: an absurd value can NEVER become `u64::MAX` — a
    /// limit that reads as set and is no limit at all (the same trap of the
    /// saturating `as u64` the volume quota already paid).
    #[test]
    fn parse_io_rate_refuses_invalid_input_instead_of_saturating() {
        for bad in ["", "abc", "0", "-5", "99999999999t", "10xb"] {
            assert!(
                parse_io_rate(bad, true).is_err(),
                "accepted the invalid value {bad:?}"
            );
        }
        // IOPS does not take size suffixes.
        assert!(parse_io_rate("10mb", false).is_err());
        // And the error names the flag, so the user knows which one to fix.
        let e = compose_io_max(None, Some("xpto"), None, None).unwrap_err();
        assert!(e.contains("--device-write-bps"), "{e}");
    }

    use super::super::util::compose_command;
    use super::infra;
    use super::{compose_io_max, parse_io_rate};
    use super::{
        container_ips, fmt_ports, fmt_status, next_extra_idx, normalize_container_spec,
        parse_cri_log_line, parse_signal, policy_supervised, reexec_env,
        unix_secs_to_rfc3339_prefix, valid_container_name, ContainerSpec,
    };
    use delonix_compute::{Container, ExtraNet};
    use delonix_model::records::Status;

    /// REGRESSION: the firewall used to be keyed on `c.ip` alone, so every additional
    /// network was ungoverned — reproduced live, an `ingress policy deny` container
    /// answered normally on its second address. The primary must come FIRST (the chain is
    /// named after it, and `do_unfirewall` finds it by that name).
    #[test]
    fn container_ips_covers_every_network_primary_first() {
        let mut c = Container::new(
            "id".into(),
            "t".into(),
            "img".into(),
            vec!["sh".to_string()],
            "max".into(),
        );
        c.ip = Some("10.209.0.5".into());
        c.extra_networks = vec![
            ExtraNet {
                network: "net2".into(),
                ip: "10.239.0.5".into(),
                idx: 1,
            },
            ExtraNet {
                network: "net3".into(),
                ip: "10.232.0.5".into(),
                idx: 2,
            },
        ];
        assert_eq!(
            container_ips(&c),
            vec!["10.209.0.5", "10.239.0.5", "10.232.0.5"]
        );
        // A `--net host` container has no SDN address at all — never an empty string,
        // which would reach the holder as a malformed IP.
        let mut host_net = c.clone();
        host_net.ip = None;
        host_net.extra_networks.clear();
        assert!(container_ips(&host_net).is_empty());
        // An extra network with a blank IP (a half-written record) is skipped, not
        // forwarded as an empty token in the comma-separated control line.
        let mut blank = c.clone();
        blank.extra_networks[0].ip = String::new();
        assert_eq!(container_ips(&blank), vec!["10.209.0.5", "10.232.0.5"]);
    }

    /// The teardown `kill` now does is gated on this, so the gate decides
    /// whether a published port is released. It is stated as the closed set of
    /// signals that do NOT end a process: `CHLD`/`URG`/`WINCH` are ignored by
    /// default, `STOP`/`TSTP`/`TTIN`/`TTOU` stop and `CONT` resumes —
    /// everything else on Linux terminates, including the ones a partial
    /// "fatal signals" list tends to forget.
    #[test]
    fn only_the_signals_that_cannot_kill_skip_the_kill_teardown() {
        for sig in [
            libc::SIGCHLD,
            libc::SIGURG,
            libc::SIGWINCH,
            libc::SIGSTOP,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGCONT,
        ] {
            assert!(
                !super::signal_may_end_the_container(sig),
                "signal {sig} does not end a process, so kill must not tear down"
            );
        }
        for sig in [
            libc::SIGKILL,
            libc::SIGTERM,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGHUP,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGPIPE,
            libc::SIGALRM,
            libc::SIGABRT,
            libc::SIGSEGV,
            libc::SIGXCPU,
            libc::SIGSYS,
        ] {
            assert!(
                super::signal_may_end_the_container(sig),
                "signal {sig} terminates by default, so kill must release the ports"
            );
        }
    }

    /// `ended_within` answers "is the recorded process gone?", and a record the
    /// `--rm` supervisor already took counts as gone — otherwise `kill` of a
    /// `-d --rm` container would wait out the whole grace for a record nobody
    /// was going to update.
    #[test]
    fn ended_within_sees_a_dead_pid_and_a_vanished_record() {
        let tmp = tempfile::tempdir().unwrap();
        let store = delonix_state::Store::open(tmp.path()).unwrap();
        let instant = std::time::Duration::from_millis(0);

        let dead_pid = std::process::Command::new("true")
            .spawn()
            .and_then(|mut ch| {
                let id = ch.id() as i32;
                ch.wait().map(|_| id)
            })
            .unwrap();
        let mut c = delonix_compute::Container::new(
            "kill000000000000".into(),
            "killed".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        c.status = delonix_model::records::Status::Running;
        c.pid = Some(dead_pid);
        c.pid_starttime = None;
        store.save(&c).unwrap();
        assert!(
            super::ended_within(&store, &c.id, instant),
            "a reaped pid is gone, with no waiting at all"
        );

        store.remove(&c.id).unwrap();
        assert!(
            super::ended_within(&store, &c.id, instant),
            "a record the --rm supervisor took counts as ended"
        );

        // A live process is NOT reported as ended, and the budget is honoured.
        let me = std::process::id() as i32;
        let mut alive = c.clone();
        alive.id = "kill000000000001".into();
        alive.name = "alive".into();
        alive.pid = Some(me);
        alive.pid_starttime = delonix_node::proc_starttime(me);
        store.save(&alive).unwrap();
        let budget = std::time::Duration::from_millis(60);
        let started = std::time::Instant::now();
        assert!(
            !super::ended_within(&store, &alive.id, budget),
            "a container that survived the signal must not be torn down"
        );
        assert!(
            started.elapsed() >= budget,
            "the grace must actually be waited out before giving up"
        );
    }

    #[test]
    fn parse_signal_accepts_name_number_and_case_variants() {
        assert_eq!(parse_signal("9").unwrap(), libc::SIGKILL);
        assert_eq!(parse_signal("KILL").unwrap(), libc::SIGKILL);
        assert_eq!(parse_signal("kill").unwrap(), libc::SIGKILL);
        assert_eq!(parse_signal("SIGKILL").unwrap(), libc::SIGKILL);
        assert_eq!(parse_signal("term").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("HUP").unwrap(), libc::SIGHUP);
        assert!(parse_signal("NOTASIGNAL").is_err());
    }

    #[test]
    fn parse_cri_log_line_recognizes_the_format_and_rejects_raw_text() {
        let (ts, body) =
            parse_cri_log_line("2026-07-26T15:30:00.123456789Z stdout F hello world").unwrap();
        assert_eq!(ts, "2026-07-26T15:30:00.123456789Z");
        assert_eq!(body, "hello world");
        // Partial-record marker ("P") also parses — only the timestamp shape gates it.
        assert!(parse_cri_log_line("2026-07-26T15:30:00.123456789Z stdout P partial").is_some());
        assert!(parse_cri_log_line("plain raw log line, no timestamp").is_none());
        assert!(parse_cri_log_line("").is_none());
    }

    /// Cross-checked against real `date -u -d @<secs>` output — the whole point
    /// of this function is that its output has to be lexicographically
    /// comparable against a REAL CRI log line's own timestamp text.
    #[test]
    fn unix_secs_to_rfc3339_prefix_matches_date_u() {
        assert_eq!(unix_secs_to_rfc3339_prefix(0), "1970-01-01T00:00:00");
        assert_eq!(
            unix_secs_to_rfc3339_prefix(1_700_000_000),
            "2023-11-14T22:13:20"
        );
        assert_eq!(
            unix_secs_to_rfc3339_prefix(1_753_547_686),
            "2025-07-26T16:34:46"
        );
    }

    /// `--tail N` used to refuse a plain log, and said so in its own help:
    /// "per-line timestamps needed to find the last N". The premise is false,
    /// and this is the test that says so — the last N lines of a log with no
    /// timestamp at all are still the last N lines.
    #[test]
    fn tail_raw_bytes_counts_lines_without_any_timestamp() {
        let log = b"line-1\nline-2\nline-3\nline-4\nline-5\n";
        assert_eq!(super::tail_raw_bytes(log, 1), b"line-5\n");
        assert_eq!(super::tail_raw_bytes(log, 2), b"line-4\nline-5\n");
        // Fewer lines than asked for yields the whole log, as docker does.
        assert_eq!(super::tail_raw_bytes(log, 99), log);
        assert_eq!(super::tail_raw_bytes(log, 5), log);
        // `--tail 0` shows nothing, not everything.
        assert_eq!(super::tail_raw_bytes(log, 0), b"");
        // A log whose last line has no newline yet (still being written).
        assert_eq!(super::tail_raw_bytes(b"a\nb\nc", 2), b"b\nc");
        assert_eq!(super::tail_raw_bytes(b"only-one", 1), b"only-one");
        assert_eq!(super::tail_raw_bytes(b"", 3), b"");
    }

    /// WHY this returns bytes and not a `String`: a plain log is whatever the
    /// process wrote. Passing it through `String::from_utf8_lossy` — which is
    /// what the CRI path does — would turn each invalid byte into U+FFFD, so a
    /// flag that only claims to count lines would corrupt the output. Proven
    /// on the wire too: `logs --tail 2` on a container that printed `\xff\xfe`
    /// gave back those two bytes, not `ef bf bd ef bf bd`.
    #[test]
    fn tail_raw_bytes_does_not_mangle_bytes_that_are_not_utf8() {
        let log = b"primeira\n\xff\xfebinario\nultima\n";
        let cut = super::tail_raw_bytes(log, 2);
        assert_eq!(cut, b"\xff\xfebinario\nultima\n");
        // The two bytes survive as themselves...
        assert_eq!(&cut[..2], b"\xff\xfe");
        // ...and this is what the CRI path would have done to them instead.
        assert!(String::from_utf8_lossy(cut).contains('\u{fffd}'));
    }

    #[test]
    fn backlog_is_cri_reads_the_log_and_not_the_flags() {
        let cri = b"2026-12-15T16:17:07.427469523Z stdout F line-1\n\
                    2026-12-15T16:17:08.430583120Z stdout F line-2\n";
        assert!(super::backlog_is_cri(cri));
        assert!(!super::backlog_is_cri(b"line-1\nline-2\n"));
        // ONE non-record line is enough: a half-CRI log would make `--since`
        // silently drop the lines it cannot read a timestamp from.
        assert!(!super::backlog_is_cri(
            b"2026-12-15T16:17:07.427469523Z stdout F line-1\nline-2\n"
        ));
        // An empty log answers yes, so `--timestamps` on a container that has
        // written nothing keeps printing nothing instead of erroring.
        assert!(super::backlog_is_cri(b""));
        assert!(super::backlog_is_cri(b"\n"));
    }

    #[test]
    fn parse_duration_takes_the_go_spellings_docker_documents() {
        assert_eq!(super::parse_duration("30s"), Some(30));
        assert_eq!(super::parse_duration("5m"), Some(300));
        assert_eq!(super::parse_duration("2h"), Some(7_200));
        assert_eq!(super::parse_duration("3d"), Some(259_200));
        assert_eq!(super::parse_duration("1h30m"), Some(5_400));
        assert_eq!(super::parse_duration("1d2h3m4s"), Some(93_784));
        // A bare number is NOT a duration: `--since` reads it as Unix seconds,
        // which is the only spelling that used to work.
        assert_eq!(super::parse_duration("300"), None);
        // A trailing unitless number is a typo, not "30 of something".
        assert_eq!(super::parse_duration("1h30"), None);
        assert_eq!(super::parse_duration("5x"), None);
        assert_eq!(super::parse_duration("m5"), None);
        assert_eq!(super::parse_duration(""), None);
    }

    #[test]
    fn rfc3339_threshold_fills_omitted_fields_with_the_start_of_the_period() {
        assert_eq!(
            super::rfc3339_threshold("2026-12-15").unwrap(),
            "2026-12-15T00:00:00"
        );
        assert_eq!(
            super::rfc3339_threshold("2026-12-15T10:00").unwrap(),
            "2026-12-15T10:00:00"
        );
        assert_eq!(
            super::rfc3339_threshold("2026-12-15T10:20:30Z").unwrap(),
            "2026-12-15T10:20:30"
        );
        assert_eq!(
            super::rfc3339_threshold("2026-12-15T10:20:30.123456789Z").unwrap(),
            "2026-12-15T10:20:30"
        );
    }

    /// Each refusal has to name its OWN cause. The first cut of this had one
    /// message for all of them, which told the reader of `--since 2026-13-01`
    /// that their value "carries a zone offset" — it carries no such thing.
    #[test]
    fn rfc3339_threshold_names_the_actual_reason_it_refused() {
        assert!(super::rfc3339_threshold("2026-12-15T10:00:00+01:00")
            .unwrap_err()
            .contains("zone offset"));
        assert!(super::rfc3339_threshold("2026-12-15T10:00:00-03:00")
            .unwrap_err()
            .contains("zone offset"));
        assert!(super::rfc3339_threshold("2026-13-01")
            .unwrap_err()
            .contains("01-12"));
        assert!(super::rfc3339_threshold("2026-12-32")
            .unwrap_err()
            .contains("01-31"));
        assert!(super::rfc3339_threshold("2026-12-15T25:00:00")
            .unwrap_err()
            .contains("00-23"));
        assert!(super::rfc3339_threshold("2026-12-15T10:60:00")
            .unwrap_err()
            .contains("00-23"));
        assert!(super::rfc3339_threshold("2026-12-15T1:00")
            .unwrap_err()
            .contains("HH:MM"));
        assert!(super::rfc3339_threshold("2026-12")
            .unwrap_err()
            .contains("YYYY-MM-DD"));
    }

    /// The three families `--since` accepts, against a fixed `now` so the test
    /// doesn't move with the clock. NOW is 2026-12-15T12:00:00Z.
    #[test]
    fn since_threshold_reads_durations_instants_and_unix_seconds() {
        const NOW: u64 = 1_797_336_000;
        assert_eq!(
            super::unix_secs_to_rfc3339_prefix(NOW),
            "2026-12-15T12:00:00"
        );
        // a duration back from now
        assert_eq!(
            super::since_threshold("5m", NOW).unwrap(),
            "2026-12-15T11:55:00"
        );
        assert_eq!(
            super::since_threshold("2h", NOW).unwrap(),
            "2026-12-15T10:00:00"
        );
        assert_eq!(
            super::since_threshold("1d", NOW).unwrap(),
            "2026-12-14T12:00:00"
        );
        // an absolute UTC instant, which ignores `now` entirely
        assert_eq!(
            super::since_threshold("2026-12-15T09:30:00Z", NOW).unwrap(),
            "2026-12-15T09:30:00"
        );
        // bare Unix seconds — the ONLY spelling that worked before 2026-12-15,
        // kept because scripts were written against it.
        assert_eq!(
            super::since_threshold("1700000000", NOW).unwrap(),
            "2023-11-14T22:13:20"
        );
        // A duration can't reach before the epoch.
        assert_eq!(
            super::since_threshold("3d", 60).unwrap(),
            "1970-01-01T00:00:00"
        );
    }

    /// The defect this flag had: `--since 1m` — the spelling `docker logs`
    /// documents and the first one a reader reaches for — died in clap with
    /// "invalid digit found in string", because the field was an `Option<u64>`.
    #[test]
    fn since_threshold_refuses_with_a_message_that_lists_what_it_takes() {
        const NOW: u64 = 1_797_336_000;
        let e = super::since_threshold("bogus", NOW)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a duration"), "{e}");
        for spelling in ["30s", "5m", "2h", "3d", "1h30m", "2026-12-15", "1700000000"] {
            assert!(
                e.contains(spelling),
                "a mensagem não oferece {spelling}: {e}"
            );
        }
        assert!(super::since_threshold("", NOW).is_err());
        assert!(super::since_threshold("99999999999999999999", NOW).is_err());
    }

    #[test]
    fn since_prefix_is_less_than_or_equal_to_a_real_timestamp_of_the_same_second() {
        // The actual property `--since` relies on: a bare-seconds prefix must
        // compare <= any real (fractional-nanosecond) CRI timestamp for that
        // same second, so `ts >= threshold` includes the whole second.
        let threshold = unix_secs_to_rfc3339_prefix(1_753_547_686);
        let real_line_ts = "2025-07-26T16:34:46.999999999Z";
        assert!(real_line_ts >= threshold.as_str());
        let earlier = "2025-07-26T16:34:45.999999999Z";
        assert!(earlier < threshold.as_str());
    }

    #[test]
    fn containerspec_accepts_legacy_restart_and_canonical_restartpolicy() {
        let legacy: ContainerSpec =
            serde_yaml::from_str("image: alpine\nrestart: always\n").unwrap();
        assert_eq!(legacy.restart, "always");
        let canon: ContainerSpec =
            serde_yaml::from_str("image: alpine\nrestartPolicy: always\n").unwrap();
        assert_eq!(canon.restart, "always");
        // Without the field → the default `no`.
        let empty: ContainerSpec = serde_yaml::from_str("image: alpine\n").unwrap();
        assert_eq!(empty.restart, "no");
    }

    /// REAL BUG, caught generating the JSON Schema and present in a PUBLISHED
    /// example (`examples/networking/dependency.yaml`): `env: { K: v }` — the
    /// form anyone coming from compose or k8s writes — was accepted and silently
    /// DISCARDED, because `env` was removed before checking whether the mapping
    /// really was the grouped form. The example's Postgres started with no
    /// password at all.
    #[test]
    fn env_as_a_simple_map_is_not_discarded() {
        let v: serde_yaml::Value =
            serde_yaml::from_str("image: postgres:16\nenv: { POSTGRES_PASSWORD: dev, DEBUG: 1 }\n")
                .unwrap();
        let out = super::normalize_container_spec(v);
        let env = out.get("env").unwrap().as_sequence().unwrap();
        let mut got: Vec<String> = env
            .iter()
            .map(|x| x.as_str().unwrap().to_string())
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec!["DEBUG=1".to_string(), "POSTGRES_PASSWORD=dev".to_string()]
        );
    }

    /// ...and the GROUPED form stays the grouped form. It is the presence of
    /// one of the four known keys that identifies it, not the fact of being a
    /// mapping — otherwise the fix above would trade one silent loss for
    /// another.
    #[test]
    fn grouped_env_still_gets_hoisted() {
        let v: serde_yaml::Value = serde_yaml::from_str(
            "image: nginx\nenv:\n  vars: [K=v]\n  files: [.env]\n  secretFiles: true\n",
        )
        .unwrap();
        let out = super::normalize_container_spec(v);
        assert_eq!(
            out.get("env").unwrap().as_sequence().unwrap()[0]
                .as_str()
                .unwrap(),
            "K=v"
        );
        assert!(out.get("envFile").is_some());
        assert_eq!(out.get("secretFiles").unwrap().as_bool(), Some(true));
    }

    #[test]
    fn normalize_container_spec_leaves_the_flat_form_intact() {
        let flat: serde_yaml::Value =
            serde_yaml::from_str("image: nginx\nnetwork: host\nenv: [K=v]\nmemory: 1G\n").unwrap();
        assert_eq!(flat.clone(), normalize_container_spec(flat));
    }

    #[test]
    fn normalize_container_spec_hoists_all_the_groups() {
        let grouped: serde_yaml::Value = serde_yaml::from_str(
            "image: nginx\n\
             resources:\n\
             \x20 memory: 512M\n\
             \x20 cpus: \"2.0\"\n\
             network:\n\
             \x20 name: my-net\n\
             \x20 ports: [\"8080:80\"]\n\
             \x20 expose: 80\n\
             \x20 alias: [web]\n\
             security:\n\
             \x20 privileged: true\n\
             \x20 capAdd: [NET_ADMIN]\n\
             storage:\n\
             \x20 volumes: [\"data:/var/lib\"]\n\
             \x20 tmpfs: [\"/scratch\"]\n\
             env:\n\
             \x20 vars: [\"KEY=value\"]\n\
             \x20 secrets: [db-pass]\n\
             limits:\n\
             \x20 ulimit: [\"nofile=1024\"]\n\
             \x20 gpus: all\n",
        )
        .unwrap();
        let spec: ContainerSpec =
            serde_yaml::from_value(normalize_container_spec(grouped)).unwrap();
        assert_eq!(spec.image, "nginx");
        assert_eq!(spec.memory.as_deref(), Some("512M"));
        assert_eq!(spec.cpus.as_deref(), Some("2.0"));
        assert_eq!(spec.network, "my-net");
        assert_eq!(spec.ports, vec!["8080:80".to_string()]);
        assert_eq!(spec.expose, Some(80));
        assert_eq!(spec.network_alias, vec!["web".to_string()]);
        assert!(spec.privileged);
        assert_eq!(spec.cap_add, vec!["NET_ADMIN".to_string()]);
        assert_eq!(spec.volumes, vec!["data:/var/lib".to_string()]);
        assert_eq!(spec.tmpfs, vec!["/scratch".to_string()]);
        assert_eq!(spec.env, vec!["KEY=value".to_string()]);
        assert_eq!(spec.secret, vec!["db-pass".to_string()]);
        assert_eq!(spec.ulimit, vec!["nofile=1024".to_string()]);
        assert_eq!(spec.gpus.as_deref(), Some("all"));
    }

    #[test]
    fn unknown_sub_key_in_the_group_is_reported() {
        use super::unknown_group_keys;
        let v: serde_yaml::Value = serde_yaml::from_str(
            "image: nginx\nresources:\n  bogus: 128M\nsecurity:\n  privileged: true\n",
        )
        .unwrap();
        assert_eq!(unknown_group_keys(&v), vec!["resources.bogus"]);
    }

    /// `env: {KEY: value}` is the form whoever comes from compose writes, and
    /// each key there is a user variable — warning about them would be noise on
    /// top of a correct manifest. Only the GROUPED form is checked.
    #[test]
    fn flat_env_generates_no_warnings() {
        use super::unknown_group_keys;
        let flat: serde_yaml::Value =
            serde_yaml::from_str("image: nginx\nenv:\n  POSTGRES_PASSWORD: dev\n").unwrap();
        assert!(unknown_group_keys(&flat).is_empty());
        let grouped: serde_yaml::Value =
            serde_yaml::from_str("image: nginx\nenv:\n  vars: [A=1]\n  bogus: x\n").unwrap();
        assert_eq!(unknown_group_keys(&grouped), vec!["env.bogus"]);
    }

    #[test]
    fn normalize_container_spec_explicit_flat_form_wins_over_the_group() {
        let mixed: serde_yaml::Value = serde_yaml::from_str(
            "image: nginx\nmemory: 2G\nresources:\n  memory: 512M\n  cpus: \"4.0\"\n",
        )
        .unwrap();
        let spec: ContainerSpec = serde_yaml::from_value(normalize_container_spec(mixed)).unwrap();
        assert_eq!(
            spec.memory.as_deref(),
            Some("2G"),
            "the explicit flat memory should win"
        );
        assert_eq!(
            spec.cpus.as_deref(),
            Some("4.0"),
            "with no collision, the group's one applies"
        );
    }

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    fn c_with_extras(idxs: &[u32]) -> Container {
        let mut c = Container::new(
            "id".into(),
            "t".into(),
            "img".into(),
            v(&["sh"]),
            "max".into(),
        );
        c.extra_networks = idxs
            .iter()
            .map(|i| ExtraNet {
                network: format!("n{i}"),
                ip: "10.0.0.2".into(),
                idx: *i,
            })
            .collect();
        c
    }

    /// NaaS S1 review, A4: a record written before `firewall_or_new` existed can
    /// carry the namespace `default` for a `teama` container. Enforced as
    /// written, the chain accepted `default` and dropped `teama` — the isolation
    /// inverted. The container's namespace wins, both when enforcing and when
    /// editing the record.
    #[test]
    fn the_containers_namespace_wins_over_a_stale_record() {
        let mut c = c_with_extras(&[]);
        c.namespace = "teama".into();
        c.firewall = Some(delonix_model::records::ContainerFw {
            enabled: true,
            policy_out: "deny".into(),
            namespace: "default".into(),
            ..Default::default()
        });
        let enforced =
            crate::cmd::container::firewall_to_enforce(&c).expect("an enabled record is enforced");
        assert_eq!(enforced.namespace, "teama");
        assert_eq!(
            enforced.policy_out, "deny",
            "the rest of the record is kept"
        );
        assert_eq!(
            crate::cmd::container::firewall_or_new(&c).namespace,
            "teama"
        );
        // No record at all: still the container's namespace.
        c.firewall = None;
        assert_eq!(
            crate::cmd::container::firewall_or_new(&c).namespace,
            "teama"
        );
        assert_eq!(
            crate::cmd::container::firewall_to_enforce(&c)
                .unwrap()
                .namespace,
            "teama"
        );
    }

    #[test]
    fn extra_network_index_starts_at_1_and_reuses_holes() {
        // eth0 is always the primary network, so the extras start at 1.
        assert_eq!(next_extra_idx(&c_with_extras(&[])), 1);
        assert_eq!(next_extra_idx(&c_with_extras(&[1, 2])), 3);
        // A --net-disconnect of the middle one leaves a hole: it's reused, otherwise
        // the index would climb forever and the interface names would drift off eth1..N.
        assert_eq!(next_extra_idx(&c_with_extras(&[1, 3])), 2);
    }

    #[test]
    fn cp_distinguishes_container_from_host_path() {
        use super::split_cp_arg;
        assert_eq!(
            split_cp_arg("web:/etc/conf"),
            Some(("web".into(), "/etc/conf".into()))
        );
        assert_eq!(
            split_cp_arg("web:relative"),
            Some(("web".into(), "relative".into()))
        );
        // Pure host paths.
        assert_eq!(split_cp_arg("/tmp/x"), None);
        assert_eq!(split_cp_arg("file.txt"), None);
        // The ':' MUST come before any '/', otherwise a host path with a colon in
        // the name (`./a:b/c`, `/mnt/disk:1/f`) would be read as a container named
        // "./a" — and cp would write to the wrong place.
        assert_eq!(split_cp_arg("./a:b/c"), None);
        assert_eq!(split_cp_arg("/mnt/disk:1/f"), None);
        // An empty name is not a container.
        assert_eq!(split_cp_arg(":/etc"), None);
    }

    /// REGRESSION (HIGH, CVE-2019-14271 class): `container cp` must never
    /// DEREFERENCE a symlink that lives inside the container's filesystem. On a
    /// STOPPED container the rootfs is a plain host directory (no kernel-confined
    /// `/proc/<pid>/root`), and the old `copy_recursive` used `src.is_dir()` +
    /// `std::fs::copy`, both of which FOLLOW symlinks — so a `cp` from a
    /// container that shipped `secret -> /etc/shadow` copied the HOST file's
    /// bytes out. The fix copies the LINK itself; the target is never read.
    #[test]
    fn cp_does_not_follow_a_container_symlink_outward() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        // A host secret OUTSIDE any container rootfs.
        let secret = tmp.path().join("host-secret");
        std::fs::write(&secret, b"TOPSECRET").unwrap();
        // The container side being copied FROM: a dir holding a planted link.
        let csrc = tmp.path().join("rootfs-export");
        std::fs::create_dir_all(&csrc).unwrap();
        symlink(&secret, csrc.join("leak")).unwrap();
        std::fs::write(csrc.join("plain.txt"), b"ok").unwrap();
        // Where the user asked the copy to land.
        let out = tmp.path().join("out");

        super::copy_recursive(&csrc, &out).unwrap();

        // The link is recreated AS a link — its target's bytes were never read.
        let md = std::fs::symlink_metadata(out.join("leak")).unwrap();
        assert!(
            md.file_type().is_symlink(),
            "cp dereferenced a container symlink and exfiltrated the host file"
        );
        // Regular files still copy normally.
        assert_eq!(std::fs::read(out.join("plain.txt")).unwrap(), b"ok");
    }

    /// A tar stream round-trips, and nothing in it leaves the container: not by
    /// `..`, not by an absolute name, not through a link in the destination.
    #[test]
    fn a_tar_stream_goes_out_and_back_in_confined() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, root) = (tmp.path().join("w"), tmp.path().join("root"));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::write(src.join("sub/a"), b"a").unwrap();
        std::os::unix::fs::symlink("sub/a", src.join("l")).unwrap();
        let mut stream = Vec::new();
        super::tar_out(&src, "/w", &mut stream).unwrap();
        let inside = |p: &std::path::Path| {
            super::runtime::safe_bind_target(
                root.to_str().unwrap(),
                std::path::Path::new("/tmp").join(p).to_str().unwrap(),
            )
        };
        super::untar_into(stream.as_slice(), inside).unwrap();
        assert_eq!(std::fs::read(root.join("tmp/w/sub/a")).unwrap(), b"a");
        assert!(root.join("tmp/w/l").is_symlink());

        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"host").unwrap();
        std::os::unix::fs::symlink(&victim, root.join("tmp/hook")).unwrap();
        let mut evil = tar::Builder::new(Vec::new());
        for name in ["../../victim", "/abs", "hook"] {
            let mut h = tar::Header::new_gnu();
            h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
            h.set_size(4);
            h.set_mode(0o644);
            h.set_cksum();
            evil.append(&h, &b"evil"[..]).unwrap();
        }
        super::untar_into(evil.into_inner().unwrap().as_slice(), inside).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"host");
        assert_eq!(std::fs::read(root.join("tmp/abs")).unwrap(), b"evil");
        assert_eq!(std::fs::read(root.join("victim")).unwrap(), b"evil");
    }

    /// `docker cp`'s own table (#1758).
    #[test]
    fn cp_lands_where_docker_puts_it() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |p: &str| tmp.path().join(p);
        std::fs::create_dir_all(at("w/sub")).unwrap();
        std::fs::create_dir_all(at("into/taken")).unwrap();
        for f in ["f", "taken", "w/a", "into/a"] {
            std::fs::write(at(f), f).unwrap();
        }
        let to = |src: &str, dst: &str| {
            super::cp_target(&at(src.trim_end_matches("/.")), src, at(dst), dst, false).map(|p| {
                p.strip_prefix(tmp.path())
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string()
            })
        };
        // A directory goes INSIDE one that exists; only `/.` means its contents.
        assert_eq!(to("w", "into").unwrap(), "into/w");
        assert_eq!(to("w/", "into/").unwrap(), "into/w");
        assert_eq!(to("w/.", "into").unwrap(), "into");
        assert_eq!(to("w", "new").unwrap(), "new");
        // A file goes inside a directory, or takes the name given.
        assert_eq!(to("f", "into").unwrap(), "into/f");
        assert_eq!(to("f", "new").unwrap(), "new");
        assert_eq!(to("f", "into/a").unwrap(), "into/a");
        // Nothing is invented: not a parent, not a directory, not a replacement.
        assert!(to("f", "nodir/").is_err());
        assert!(to("f", "no/such/x").is_err());
        assert!(to("w", "no/such").is_err());
        assert!(to("w", "f").is_err());
        assert!(to("taken", "into").is_err());
        assert!(to("missing", "into").is_err());
    }

    /// REGRESSION (HIGH): the WRITE direction. Copying INTO a container must not
    /// write THROUGH a symlink sitting at the destination — the old code's
    /// `std::fs::copy(src, dst)` followed `dst`, so a container that shipped
    /// `hook -> /host/victim` let `cp file container:/hook` overwrite the host
    /// file. The fix unlinks the planted symlink first and writes a real node.
    #[test]
    fn cp_does_not_write_through_a_symlink_at_the_destination() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("host-victim");
        std::fs::write(&victim, b"original").unwrap();
        // The destination node, a symlink pointing at the host victim.
        let dst_link = tmp.path().join("rootfs").join("hook");
        std::fs::create_dir_all(dst_link.parent().unwrap()).unwrap();
        symlink(&victim, &dst_link).unwrap();
        // What the user is copying in.
        let src = tmp.path().join("payload");
        std::fs::write(&src, b"payload").unwrap();

        super::copy_recursive(&src, &dst_link).unwrap();

        // The host victim is untouched; the write landed on a real in-rootfs node.
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"original",
            "cp wrote THROUGH a destination symlink onto a host file"
        );
        let md = std::fs::symlink_metadata(&dst_link).unwrap();
        assert!(!md.file_type().is_symlink(), "the planted link survived");
        assert_eq!(std::fs::read(&dst_link).unwrap(), b"payload");
    }

    /// REGRESSION (HIGH): the top-level `container:/path` is confined to the
    /// rootfs — `..` cannot climb above it, and a rootfs symlink is resolved
    /// WITHIN the rootfs (an absolute target restarts at the rootfs, never at the
    /// host `/`). This is the `safe_bind_target` reuse the `cp` fix relies on.
    #[test]
    fn cp_confines_dot_dot_and_symlink_of_the_container_path() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("rootfs");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        // An image-planted absolute symlink inside the rootfs.
        symlink("/etc", root.join("escape")).unwrap();
        let root_s = root.to_string_lossy();

        // `..` is clamped at the rootfs — never the host's /etc/passwd.
        let p = delonix_linux::safe_bind_target(&root_s, "../../../../etc/passwd").unwrap();
        assert!(p.starts_with(&root), "`..` escaped the rootfs: {p:?}");
        // The absolute symlink resolves to the rootfs's OWN /etc, not the host's.
        let q = delonix_linux::safe_bind_target(&root_s, "escape/passwd").unwrap();
        assert_eq!(q, root.join("etc").join("passwd"), "symlink escaped: {q:?}");
    }

    #[test]
    fn valid_container_name_refuses_dots_and_other_exploits() {
        // HIGH fixed here: a dotted name is indistinguishable from an
        // external FQDN to the DNS resolver's whole-name match — reject it.
        assert!(!valid_container_name("registry.npmjs.org"));
        assert!(!valid_container_name("api.github.com"));
        assert!(!valid_container_name(""));
        assert!(!valid_container_name("-x"));
        // legitimate names (incl. the auto-derived "king-place-NN" pattern).
        assert!(valid_container_name("njinga-benguela-07"));
        assert!(valid_container_name("web"));
        assert!(valid_container_name("my_app-2"));
    }

    #[test]
    fn ports_in_docker_ps_format() {
        assert_eq!(fmt_ports(&v(&["8080:80/tcp"])), "8080->80/tcp");
        // Without an explicit protocol, tcp (docker's default).
        assert_eq!(fmt_ports(&v(&["8080:80"])), "8080->80/tcp");
        assert_eq!(
            fmt_ports(&v(&["8080:80", "53:53/udp"])),
            "8080->80/tcp, 53->53/udp"
        );
        assert_eq!(fmt_ports(&[]), "");
    }

    #[test]
    fn status_in_docker_ps_format() {
        assert_eq!(fmt_status(&Status::Running, Some(300)), "Up 5 minutes");
        assert_eq!(
            fmt_status(&Status::Paused, Some(300)),
            "Up 5 minutes (Paused)"
        );
        assert_eq!(fmt_status(&Status::Stopped, None), "Exited (0)");
        assert_eq!(fmt_status(&Status::Failed(137), None), "Exited (137)");
        assert_eq!(fmt_status(&Status::Crashed, None), "Dead");
        assert_eq!(fmt_status(&Status::Created, None), "Created");
        // Running with no readable uptime invents no duration.
        assert_eq!(fmt_status(&Status::Running, None), "Up");
    }

    #[test]
    fn user_args_replace_cmd_but_keep_entrypoint() {
        let ep = v(&["/docker-entrypoint.sh"]);
        let cmd = v(&["nginx", "-g", "daemon off;"]);
        assert_eq!(
            compose_command(&ep, &cmd, &v(&["sh", "-c", "echo hi"])),
            v(&["/docker-entrypoint.sh", "sh", "-c", "echo hi"])
        );
    }

    #[test]
    fn no_user_args_uses_cmd() {
        assert_eq!(
            compose_command(&v(&["/entry"]), &v(&["serve"]), &[]),
            v(&["/entry", "serve"])
        );
    }

    #[test]
    fn plain_cmd_without_entrypoint() {
        assert_eq!(
            compose_command(&[], &v(&["sleep", "1"]), &[]),
            v(&["sleep", "1"])
        );
        assert_eq!(compose_command(&[], &[], &v(&["sh"])), v(&["sh"]));
    }

    #[test]
    fn supervised_policy_only_for_active_policies() {
        assert!(!policy_supervised("no"));
        assert!(!policy_supervised(""));
        assert!(policy_supervised("always"));
        assert!(policy_supervised("unless-stopped"));
        assert!(policy_supervised("on-failure"));
        assert!(policy_supervised("on-failure:5"));
    }

    #[test]
    fn pod_shape_normalizes_to_run_opts() {
        let yaml = r#"
containers:
  - name: web
    image: nginx:latest
    command: ["/bin/sh", "-c"]
    args: ["nginx -g 'daemon off;'"]
    workingDir: /srv/app
    ports:
      - containerPort: 80
        hostPort: 8080
        protocol: TCP
    env:
      - name: FOO
        value: bar
    volumeMounts:
      - name: data
        mountPath: /data
        readOnly: true
      - name: cache
        mountPath: /cache
    resources:
      limits:
        cpu: "500m"
        memory: "256Mi"
    securityContext:
      privileged: true
      runAsUser: 1000
      readOnlyRootFilesystem: true
      capabilities:
        add: ["NET_ADMIN"]
        drop: ["ALL"]
volumes:
  - name: data
    hostPath:
      path: /srv/data
  - name: cache
    emptyDir: {}
network: mynet
restartPolicy: OnFailure
"#;
        let pod: super::PodSpec = serde_yaml::from_str(yaml).unwrap();
        let opts = super::pod_to_run_opts("web", None, pod).unwrap();
        assert_eq!(opts.image, "nginx:latest");
        // k8s `command:`/`args:` land as the entrypoint argv and its arguments,
        // each side whole — the manifest's own split, no longer reassembled with
        // `command[1..]` pushed in front of `args`.
        assert_eq!(
            opts.entrypoint.as_deref(),
            Some(["/bin/sh".to_string(), "-c".to_string()].as_slice())
        );
        assert_eq!(opts.command, vec!["nginx -g 'daemon off;'"]);
        // What actually gets exec'd is unchanged by that re-split.
        assert_eq!(
            delonix_compute::run::compose_command(
                opts.entrypoint.as_deref().unwrap(),
                &[],
                &opts.command
            ),
            ["/bin/sh", "-c", "nginx -g 'daemon off;'"]
        );
        assert_eq!(opts.workdir.as_deref(), Some("/srv/app"));
        assert_eq!(opts.ports, vec!["8080:80/tcp"]);
        assert_eq!(opts.env, vec!["FOO=bar"]);
        assert!(opts.volumes.contains(&"/srv/data:/data:ro".to_string()));
        assert_eq!(opts.tmpfs, vec!["/cache"]);
        assert_eq!(opts.cpus.as_deref(), Some("0.5"));
        assert_eq!(opts.memory.as_deref(), Some("256Mi"));
        assert!(opts.privileged);
        assert_eq!(opts.user.as_deref(), Some("1000"));
        assert!(opts.read_only);
        assert_eq!(opts.cap_add, vec!["NET_ADMIN"]);
        assert_eq!(opts.cap_drop, vec!["ALL"]);
        assert_eq!(opts.net, "mynet");
        assert_eq!(opts.restart, "on-failure");
    }

    /// A field written in its group AND flat kept the flat value and threw the
    /// grouped one away without a word, in either file order, because `hoist`
    /// opens with `if m.contains_key(to) { return; }`.
    ///
    /// Measured on `develop` 7ae9c7702: `memory: 256M` beside
    /// `resources: { memory: 1G }` validated clean, planned clean, and
    /// `manifest render` printed `memory: 256M` — whichever of the two came
    /// first in the file. On a memory ceiling that is not cosmetic.
    ///
    /// Equal values are refused too, and that is the point rather than an
    /// oversight: serde already answers `duplicate field` for a field written
    /// under both its canonical name and its alias, equal values included, so
    /// the two doors to one field now answer the same.
    #[test]
    fn a_field_written_grouped_and_flat_is_refused_instead_of_silently_resolved() {
        use super::super::manifest::{self, ManifestDoc};
        let doc = |body: &str| ManifestDoc {
            api_version: "delonix.io/v1".into(),
            kind: "Container".into(),
            metadata: manifest::Metadata {
                name: "web".into(),
                namespace: None,
                labels: Default::default(),
                annotations: Default::default(),
            },
            spec: serde_yaml::from_str(body).unwrap(),
        };
        // Both orders, different values: the silent winner used to be the flat
        // one in BOTH, which is why the order is asserted and not assumed.
        for body in [
            "image: alpine\nmemory: 256M\nresources: { memory: 1G }\n",
            "image: alpine\nresources: { memory: 1G }\nmemory: 256M\n",
            // Equal values: still two writes of one field.
            "image: alpine\nmemory: 1G\nresources: { memory: 1G }\n",
            // A second group, so this is not one hard-coded pair.
            "image: alpine\nreadOnly: true\nsecurity: { readOnly: false }\n",
        ] {
            let e = super::container_spec_of(&doc(body))
                .map(|_| ())
                .expect_err(&format!("a double write has to be refused: {body}"))
                .to_string();
            assert!(e.contains("twice"), "says what is wrong: {e}");
        }
        // Named by BOTH spellings, so the author can find them in the file.
        let e = super::container_spec_of(&doc(
            "image: alpine\nmemory: 256M\nresources: { memory: 1G }\n",
        ))
        .map(|_| ())
        .unwrap_err()
        .to_string();
        assert!(e.contains("resources.memory"), "names the grouped key: {e}");
        assert!(e.contains("`memory`"), "names the flat key: {e}");

        // And neither form ALONE is touched: this refuses a double write, not
        // the grouped shape the documentation recommends.
        for body in [
            "image: alpine\nresources: { memory: 1G }\n",
            "image: alpine\nmemory: 1G\n",
            // A group whose OTHER sub-key collides must not condemn this one.
            "image: alpine\nresources: { memory: 1G }\ncpus: '2'\n",
        ] {
            let spec = super::container_spec_of(&doc(body))
                .unwrap_or_else(|e| panic!("one spelling is not a collision: {body}: {e}"));
            assert_eq!(spec.memory.as_deref(), Some("1G"), "{body}");
        }
    }

    /// The same misspelling, by the OTHER door. `parse_restart_policy` was
    /// reached by the `--restart` flag (a clap `value_parser`) and by the
    /// Docker API shim, and by nothing on the manifest path — so a document
    /// saying `restartPolicy: alway` applied rc=0 and stored the value
    /// verbatim, where `policy_supervised` did not know it (no supervisor),
    /// `boot::wants_to_be_up` did not know it (left out of boot persistence)
    /// and `check_auto_remove` did not see the `--rm` conflict. Availability
    /// lost in silence, exactly as through the flag.
    #[test]
    fn a_manifest_restart_policy_is_valid_or_it_is_refused() {
        use super::super::manifest::{self, ManifestDoc};
        let doc = |policy: &str| ManifestDoc {
            api_version: "delonix.io/v1".into(),
            kind: "Container".into(),
            metadata: manifest::Metadata {
                name: "web".into(),
                namespace: None,
                labels: Default::default(),
                annotations: Default::default(),
            },
            spec: serde_yaml::from_str(&format!("image: alpine\nrestartPolicy: '{policy}'\n"))
                .unwrap(),
        };
        for bad in ["alway", "talvez", "ALWAYS", "always:2", "on-failure:0"] {
            // `RunOpts` has no `Debug`, so the Ok side is mapped away before
            // the error is taken.
            let e = super::doc_run_opts(&doc(bad))
                .map(|_| ())
                .expect_err(&format!("restartPolicy '{bad}' has to be refused"))
                .to_string();
            assert!(e.contains(bad), "names the refused value '{bad}': {e}");
        }
        // Both spellings of the key still work, and the value survives.
        for key in ["restartPolicy", "restart"] {
            let mut d = doc("on-failure:3");
            d.spec =
                serde_yaml::from_str(&format!("image: alpine\n{key}: on-failure:3\n")).unwrap();
            let opts = super::doc_run_opts(&d).unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(opts.restart, "on-failure:3", "{key}");
        }
    }

    /// The pattern the schema publishes and the parser that enforces it are one
    /// constant, so they cannot disagree about the NAMES.
    ///
    /// What this does NOT prove: the regex syntax itself. There is no regex
    /// crate in this tree and `AGENTS.md` forbids adding one, so the pattern
    /// string is pinned by equality here rather than executed — a deliberate
    /// limit, stated instead of implied. What it does catch is the drift that
    /// actually happens: a name added to `parse_restart_policy` and not to the
    /// published shape, or the other way round.
    #[test]
    fn the_published_restart_policy_pattern_agrees_with_the_parser() {
        assert_eq!(
            super::RESTART_POLICY_PATTERN,
            "^(no|always|unless-stopped|on-failure(:[1-9][0-9]*)?)$"
        );
        // Every bare name the parser accepts is named in the pattern...
        for good in ["no", "always", "unless-stopped", "on-failure"] {
            assert!(super::parse_restart_policy(good).is_ok(), "{good}");
            assert!(
                super::RESTART_POLICY_PATTERN.contains(good),
                "the pattern does not offer '{good}', which the parser accepts"
            );
        }
        // ...and the pattern names nothing the parser would refuse.
        let names: Vec<&str> = super::RESTART_POLICY_PATTERN
            .trim_start_matches("^(")
            .trim_end_matches(")$")
            .split('|')
            .map(|n| n.split('(').next().unwrap_or(n))
            .collect();
        assert_eq!(names, ["no", "always", "unless-stopped", "on-failure"]);
        for n in &names {
            assert!(
                super::parse_restart_policy(n).is_ok(),
                "the pattern offers '{n}', which the parser refuses"
            );
        }
    }

    /// `--restart talvez` used to be ACCEPTED (rc=0) and leave
    /// `restart_policy: null`: nothing recognised the value, so nothing ever
    /// restarted the container while the operator believed a supervisor was
    /// configured. A misspelling that costs availability, in silence.
    #[test]
    fn a_restart_policy_is_valid_or_it_is_refused() {
        for good in [
            "no",
            "always",
            "unless-stopped",
            "on-failure",
            "on-failure:3",
            "on-failure:99",
        ] {
            assert_eq!(
                super::parse_restart_policy(good).as_deref(),
                Ok(good),
                "{good}"
            );
            // Whatever passes here must be a value the supervisor understands —
            // otherwise the check is decorative. `no` is the one that
            // deliberately does not supervise.
            if good != "no" {
                assert!(
                    super::policy_supervised(good),
                    "{good} passed and the supervisor does not know it"
                );
            }
        }
        for bad in [
            "talvez",
            "alwyas",
            "on-failre",
            "",
            "ALWAYS",
            "always:2",
            "on-failure:0",
            "on-failure:abc",
            "on-failure:-1",
        ] {
            assert!(
                super::parse_restart_policy(bad).is_err(),
                "{bad} should be refused"
            );
        }
    }

    /// The flag documented `1–10000` and enforced nothing: `0`, `99999` and
    /// `abc` all landed on the kernel's default of 100, with rc=0. A range in
    /// the `--help` that the code does not check is a promise, not a fact.
    #[test]
    fn a_cgroup_weight_honours_the_range_its_help_promises() {
        for good in ["1", "100", "500", "10000"] {
            assert_eq!(
                super::parse_cgroup_weight(good).as_deref(),
                Ok(good),
                "{good}"
            );
        }
        for bad in ["0", "10001", "99999", "abc", "", "-1", "1.5", " 100"] {
            assert!(
                super::parse_cgroup_weight(bad).is_err(),
                "{bad} should be refused"
            );
        }
    }

    /// Docker `--cpu-shares` must land on `cpu.weight` through the documented
    /// mapping: the two ends pin to 1 and 10000, and 1024 (Docker's default)
    /// and 512 fall where the formula places them.
    #[test]
    fn cpu_shares_convert_to_the_promised_cpu_weight() {
        assert_eq!(super::cpu_shares_to_weight("2"), "1");
        assert_eq!(super::cpu_shares_to_weight("262144"), "10000");
        assert_eq!(super::cpu_shares_to_weight("1024"), "39");
        assert_eq!(super::cpu_shares_to_weight("512"), "20");
        // The validating parser owns the range; the two ends are accepted and
        // just past them is refused.
        for good in ["2", "512", "1024", "262144"] {
            assert_eq!(super::parse_cpu_shares(good).as_deref(), Ok(good), "{good}");
        }
        for bad in ["1", "0", "262145", "abc", "", "-1"] {
            assert!(super::parse_cpu_shares(bad).is_err(), "{bad}");
        }
        // `--blkio-weight` passes through to `io.weight`; only 10..=1000 parse.
        for good in ["10", "500", "1000"] {
            assert_eq!(
                super::parse_blkio_weight(good).as_deref(),
                Ok(good),
                "{good}"
            );
        }
        for bad in ["9", "1001", "0", "abc"] {
            assert!(super::parse_blkio_weight(bad).is_err(), "{bad}");
        }
        // `--oom-score-adj` accepts the kernel's -1000..=1000 and nothing else.
        for good in [-1000, -1, 0, 500, 1000] {
            assert_eq!(super::parse_oom_score_adj(&good.to_string()), Ok(good));
        }
        for bad in ["-1001", "1001", "abc", ""] {
            assert!(super::parse_oom_score_adj(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pod_shape_rejects_multi_container() {
        let yaml = "containers:\n  - image: a\n  - image: b\n";
        let pod: super::PodSpec = serde_yaml::from_str(yaml).unwrap();
        assert!(super::pod_to_run_opts("x", None, pod).is_err());
    }

    #[test]
    fn a_stale_reconciliation_does_not_erase_a_newer_incarnation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = delonix_state::Store::open(tmp.path()).unwrap();
        // A pid that is certainly dead: a child that already exited and was reaped.
        let dead = std::process::Command::new("true")
            .spawn()
            .and_then(|mut ch| {
                let id = ch.id() as i32;
                ch.wait().map(|_| id)
            })
            .unwrap();
        let mut stale = delonix_compute::Container::new(
            "abc123def4560000".into(),
            "web".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        stale.status = delonix_model::records::Status::Running;
        stale.pid = Some(dead);
        stale.pid_starttime = None;
        store.save(&stale).unwrap();
        // A `start` lands meanwhile: the record now names a live process.
        let me = std::process::id() as i32;
        store
            .update(&stale.id, |c| {
                c.pid = Some(me);
                c.pid_starttime = delonix_node::proc_starttime(me);
                true
            })
            .unwrap();
        // The reader still holds the old copy, which does look dead.
        assert!(super::reconcile_and_persist(&store, &mut stale));
        let rec = store.load(&stale.id).unwrap();
        assert_eq!(rec.pid, Some(me), "the newer incarnation's pid survived");
        assert!(matches!(
            rec.status,
            delonix_model::records::Status::Running
        ));
    }

    /// **A reconciliation that records a death releases the dead container's
    /// slirp.** After the write the record has no pid, and the pid was what
    /// named the slirp: `container stats` and the kind cluster listing recorded
    /// the death and left it. A `sleep` under the name `slirp4netns`, with the
    /// dead pid where the target goes, stands in for the slirp — it is found
    /// the way the real one is, by its argv.
    #[test]
    fn a_recorded_death_releases_the_containers_own_slirp() {
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        let store = delonix_state::Store::open(tmp.path()).unwrap();
        let dead = std::process::Command::new("true")
            .spawn()
            .and_then(|mut ch| {
                let id = ch.id() as i32;
                ch.wait().map(|_| id)
            })
            .unwrap();
        let mut slirp = std::process::Command::new("sleep")
            .arg0("slirp4netns")
            .args(["30", &dead.to_string()])
            .spawn()
            .expect("the stand-in slirp");
        let mut c = delonix_compute::Container::new(
            "abc123def4560001".into(),
            "web".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        c.status = delonix_model::records::Status::Running;
        c.pid = Some(dead);
        c.pid_starttime = None;
        c.ports = vec!["18000:80".into()];
        store.save(&c).unwrap();
        // The argv is the stand-in's own only after its `exec`.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(super::reconcile_and_persist(&store, &mut c));
        let mut exited = false;
        for _ in 0..30 {
            if slirp.try_wait().ok().flatten().is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = slirp.kill();
        let _ = slirp.wait();
        assert_eq!(
            store.load(&c.id).unwrap().pid,
            None,
            "the death is recorded"
        );
        assert!(
            exited,
            "the record forgot pid {dead} and its slirp was left running"
        );
    }

    #[test]
    fn a_pod_member_publishes_hot_ports_on_the_ingress() {
        let mut c = delonix_compute::Container::new(
            "id1".into(),
            "p-web".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        assert!(!super::on_ingress(&c), "no network, no pod: its own slirp");
        c.pod = Some("pod-p".into());
        assert!(super::on_ingress(&c));
        assert_eq!(
            super::ingress_address(&c).unwrap(),
            delonix_sdn::infra::container_ip("pod-p")
        );
    }

    #[test]
    fn a_notice_is_said_once_per_invocation() {
        let seen = std::sync::Mutex::new(Vec::new());
        assert!(super::first_time(&seen, "warning: volume 'a'"));
        assert!(!super::first_time(&seen, "warning: volume 'a'"));
        assert!(super::first_time(&seen, "warning: volume 'b'"));
    }

    /// `metadata.labels` has to land on the container, and a key the spec also
    /// sets must keep the SPEC's value (it comes last).
    /// The Pod shape did not INVENT the names of the cgroup2 knobs, the devices
    /// or the GPUs: it took the ones the grouped form of `kind: Container`
    /// already publishes. Derived from `CONTAINER_GROUPS` so that renaming a
    /// key there without renaming it in the Pod spec fails here, instead of
    /// shipping two spellings for one field in the Kind and its successor.
    #[test]
    fn the_pod_shape_borrows_the_containers_grouped_spelling() {
        let in_group = |group: &str, key: &str| {
            super::CONTAINER_GROUPS
                .iter()
                .find(|(g, _)| *g == group)
                .map(|(_, pairs)| pairs.iter().any(|(k, _)| *k == key))
                .unwrap_or(false)
        };
        for key in ["cpuWeight", "cpuset", "ioWeight", "cgroupParent"] {
            assert!(
                in_group("resources", key),
                "'{key}' is not a key of the Container's `resources:` group"
            );
        }
        for key in ["gpus", "devices"] {
            assert!(
                in_group("limits", key),
                "'{key}' is not a key of the Container's `limits:` group"
            );
            assert!(
                super::POD_CONTAINER_FIELDS.contains(&key),
                "'{key}' is accepted by the Container but not by a Pod member"
            );
        }
        assert!(
            super::POD_SPEC_FIELDS.contains(&"cgroupParent"),
            "the pod's shared group is a POD-level field"
        );
    }

    /// The security group's names are the Container's own too, and this one also
    /// pins the SPLIT: three of the four map, `envFile` is refused, and the
    /// difference is not a matter of taste — `--env-file` reads the applying
    /// node's filesystem, so it cannot be part of a declared state.
    #[test]
    fn the_per_container_security_group_borrows_the_containers_spelling() {
        for key in ["securityOpt", "ulimit", "logDriver", "envFile"] {
            assert!(
                super::CONTAINER_SPEC_FIELDS.contains(&key),
                "'{key}' is not a `kind: Container` field — the Pod would be inventing it"
            );
            assert!(
                super::POD_CONTAINER_FIELDS.contains(&key),
                "'{key}' is a Container field with no destination in a pod member"
            );
        }
        // And per CONTAINER, never pod-level: a ulimit, a seccomp filter and a
        // log stream belong to a process, so members may honestly differ —
        // the opposite of the netns group above.
        for key in ["securityOpt", "ulimit", "logDriver", "envFile"] {
            assert!(
                !super::POD_SPEC_FIELDS.contains(&key),
                "'{key}' is per-process; a pod-level copy would mean something else"
            );
        }
    }

    /// The netns group's four names are the Container's OWN flat spelling, not
    /// a new vocabulary: a reader migrating off `kind: Container` — which is
    /// what the engine itself advises on every apply of one — writes the same
    /// words. Before this, those four words on a Pod or an Application answered
    /// «unknown field … (check the spelling)», which was the one thing that
    /// could not be wrong about them.
    ///
    /// Asserted against `CONTAINER_SPEC_FIELDS` and not against a literal list
    /// so that renaming one of them in the Container forces this to be read.
    #[test]
    fn the_pods_netns_group_borrows_the_containers_flat_spelling() {
        for key in ["networkAlias", "knows", "netBps", "netBurst"] {
            assert!(
                super::CONTAINER_SPEC_FIELDS.contains(&key),
                "'{key}' is not a `kind: Container` field — the Pod would be inventing it"
            );
            assert!(
                super::POD_SPEC_FIELDS.contains(&key),
                "'{key}' is a Container field with no destination in a Pod"
            );
        }
        // And NOT per container: a pod is ONE netns with one address and one
        // veth, so a per-member copy of any of them would be asking for
        // something the engine cannot give.
        for key in ["networkAlias", "knows", "netBps", "netBurst"] {
            assert!(
                !super::POD_CONTAINER_FIELDS.contains(&key),
                "'{key}' is netns-level; a pod member cannot have its own"
            );
        }
    }

    #[test]
    fn metadata_labels_reach_the_run_options_and_the_spec_wins() {
        let mut meta = std::collections::BTreeMap::new();
        meta.insert("app".to_string(), "web".to_string());
        meta.insert("tier".to_string(), "front".to_string());
        let got = super::with_metadata_labels(vec!["tier=back".to_string()], &meta);
        assert_eq!(got, ["app=web", "tier=front", "tier=back"]);
        assert!(super::with_metadata_labels(vec![], &Default::default()).is_empty());
    }

    /// `diff` said `A /etc` for a directory every image has (#1788).
    #[test]
    fn a_path_the_image_has_is_changed_and_not_added() {
        let dir = tempfile::tempdir().unwrap();
        let (top, base) = (dir.path().join("top"), dir.path().join("base"));
        std::fs::create_dir_all(base.join("etc")).unwrap();
        std::fs::create_dir_all(&top).unwrap();
        let lowers = [top, base];
        assert_eq!(super::added_or_changed(&lowers, "etc"), 'C');
        assert_eq!(super::added_or_changed(&lowers, "etc/x"), 'A');
        assert_eq!(super::added_or_changed(&[], "etc"), 'A');
    }

    #[test]
    fn pod_member_run_opts_wires_shared_netns_and_labels() {
        // `kind: Pod` (multi-container): each member joins the SAME netns and is
        // labelled for membership.
        let yaml = "\
containers:
  - name: web
    image: nginx
    ports: [{ containerPort: 80, hostPort: 8080 }]
  - name: side
    image: busybox
";
        let pod: super::PodSpec = serde_yaml::from_str(yaml).unwrap();
        let opts = super::pod_member_run_opts("myapp", None, pod, "pod-myapp").unwrap();
        assert_eq!(opts.len(), 2);
        for o in &opts {
            assert_eq!(o.pod.as_deref(), Some("pod-myapp"));
            assert!(o.labels.iter().any(|l| l == "delonix.io/pod=myapp"));
            // All members share the pod hostname.
            assert_eq!(o.hostname.as_deref(), Some("myapp"));
        }
        assert_eq!(opts[0].name.as_deref(), Some("myapp-web"));
        assert_eq!(opts[1].name.as_deref(), Some("myapp-side"));
        assert_eq!(opts[0].ports, vec!["8080:80/tcp"]);
        // The declared position, stamped on each member. It is the ONLY record
        // of the manifest's order — the container keeps just the
        // `<pod>-<member>` name — and `pod::members_of` sorts by it so that
        // «the pod's first member» resolves to `web` and not to whatever
        // `read_dir` returned first (ACH-011).
        assert!(
            opts[0].labels.iter().any(|l| l == "delonix.io/pod-index=0"),
            "{:?}",
            opts[0].labels
        );
        assert!(
            opts[1].labels.iter().any(|l| l == "delonix.io/pod-index=1"),
            "{:?}",
            opts[1].labels
        );
    }

    #[test]
    fn reexec_env_pins_the_root_and_the_sockets_runtime_dir() {
        let env = reexec_env("abc123", "10.210.0.7");
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(names.contains(&"DELONIX_REEXEC_ID"), "{names:?}");
        assert!(names.contains(&"DELONIX_REEXEC_IP"), "{names:?}");
        // Both uid-derived paths, not just the state root: the 2nd pass sees
        // `geteuid() == 0` inside the holder's userns, so leaving the ingress
        // sockets' dir unpinned resolved `/run/delonix-net` and broke
        // `run/start --net <custom> -p <port>` with a bare ENOENT (v0.34.1).
        assert!(names.contains(&"DELONIX_ROOT"), "{names:?}");
        let (rt_var, rt_dir) = infra::runtime_dir_env();
        let got = env
            .iter()
            .find(|(k, _)| k == rt_var)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| panic!("{rt_var} missing from the re-exec env: {names:?}"));
        // Pinned to OUR value — the whole point is that the child must not
        // recompute it from its own (mapped) uid.
        assert_eq!(got, rt_dir.into_os_string());
    }

    // ---- continuous health check ----

    use super::{
        apply_probe, fmt_status_of, health_opts, health_probe_argv, parse_health_net,
        parse_http_spec,
    };
    use delonix_compute::{Health, HealthConfig, HealthState};

    fn hc(retries: u32, start_period: u64) -> HealthConfig {
        HealthConfig {
            retries,
            start_period_secs: start_period,
            ..HealthConfig::default()
        }
    }

    /// A compose `test: [CMD, …]` probe runs as its argv, with no shell: it is
    /// what a distroless image can answer. It used to reach the monitor as a
    /// shell line and exit 127 on every probe of the `rust` template.
    #[test]
    fn an_exec_form_probe_runs_without_a_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let images = delonix_oci::ImageStore::open(tmp.path()).unwrap();
        let mut c = delonix_compute::Container::new(
            "id".into(),
            "web".into(),
            "img:1".into(),
            vec!["/app".into()],
            "max".into(),
        );
        c.health = Some(HealthConfig {
            exec: vec!["/usr/local/bin/app".into(), "healthcheck".into()],
            ..HealthConfig::default()
        });
        match super::health_probe(&images, &c) {
            Some(super::ProbeKind::Exec(argv)) => {
                assert_eq!(argv, ["/usr/local/bin/app", "healthcheck"])
            }
            Some(super::ProbeKind::Shell(line)) => panic!("ran through a shell: {line}"),
            _ => panic!("no exec probe"),
        }
        c.health = Some(HealthConfig {
            cmd: "app healthcheck || exit 1".into(),
            ..HealthConfig::default()
        });
        assert!(
            matches!(
                super::health_probe(&images, &c),
                Some(super::ProbeKind::Shell(_))
            ),
            "a shell line still runs through the shell"
        );
    }

    #[test]
    fn health_opts_only_turns_on_when_the_user_asks() {
        let d = HealthConfig::default();
        // Just the defaults: monitoring OFF. An image with a HEALTHCHECK does not
        // start costing a process per interval just by existing.
        assert!(health_opts(
            None,
            None,
            d.interval_secs,
            d.timeout_secs,
            d.retries,
            d.start_period_secs
        )
        .is_none());
        // A --health-interval on its own is enough to turn on over the image's
        // HEALTHCHECK, without forcing the command to be repeated.
        let on = health_opts(
            None,
            None,
            5,
            d.timeout_secs,
            d.retries,
            d.start_period_secs,
        )
        .unwrap();
        assert_eq!(on.interval_secs, 5);
        assert!(on.cmd.is_empty());
        // A native probe on its own also turns the monitor on.
        let net = health_opts(
            None,
            Some(delonix_compute::NetProbe {
                port: 8080,
                http_path: Some("/healthz".into()),
            }),
            d.interval_secs,
            d.timeout_secs,
            d.retries,
            d.start_period_secs,
        )
        .unwrap();
        assert_eq!(net.net.as_ref().map(|n| n.port), Some(8080));
    }

    #[test]
    fn health_opts_never_accepts_zero() {
        // An interval of 0 would be a tight loop running a process inside the
        // container forever — clap accepts the number, we do not.
        let o = health_opts(Some("true".into()), None, 0, 0, 0, 0).unwrap();
        assert_eq!((o.interval_secs, o.timeout_secs, o.retries), (1, 1, 1));
    }

    #[test]
    fn health_net_parse_and_conflicts() {
        // `[:]PORT[/path]` with and without sugar/path.
        assert_eq!(parse_http_spec("8080").unwrap(), (8080, "/".to_string()));
        assert_eq!(
            parse_http_spec(":8080/healthz").unwrap(),
            (8080, "/healthz".to_string())
        );
        assert_eq!(
            parse_http_spec("9090/livez").unwrap(),
            (9090, "/livez".to_string())
        );
        assert!(parse_http_spec("0/x").is_err(), "port 0 is invalid");
        assert!(parse_http_spec("abc").is_err());

        // Plain TCP: no path.
        let tcp = parse_health_net(None, Some(5432), false).unwrap().unwrap();
        assert_eq!((tcp.port, tcp.http_path), (5432, None));

        // HTTP and TCP together, or either with --health-cmd: refused.
        assert!(parse_health_net(Some(":80/"), Some(80), false).is_err());
        assert!(parse_health_net(Some(":80/"), None, true).is_err());
        assert!(parse_health_net(None, Some(80), true).is_err());
        // Neither: no native probe.
        assert!(parse_health_net(None, None, true).unwrap().is_none());
    }

    #[test]
    fn apply_probe_needs_consecutive_retries_to_become_unhealthy() {
        let cfg = hc(3, 0);
        let mut st = apply_probe(None, &cfg, 1, 100, 0);
        assert_eq!(
            st.health,
            Health::Starting,
            "1 failure out of 3 is not sick yet"
        );
        st = apply_probe(Some(&st), &cfg, 1, 100, 0);
        assert_eq!(st.health, Health::Starting);
        st = apply_probe(Some(&st), &cfg, 1, 100, 0);
        assert_eq!(st.health, Health::Unhealthy);
        assert_eq!(st.failing_streak, 3);
    }

    #[test]
    fn apply_probe_one_success_resets_the_streak() {
        let cfg = hc(3, 0);
        // Two failures, one success, two failures: NEVER sick. `retries` is a
        // streak, not a total — a service that fails once an hour cannot
        // accumulate until it is declared dead.
        let mut st = apply_probe(None, &cfg, 1, 100, 0);
        st = apply_probe(Some(&st), &cfg, 1, 100, 0);
        st = apply_probe(Some(&st), &cfg, 0, 100, 0);
        assert_eq!(st.health, Health::Healthy);
        assert_eq!(st.failing_streak, 0);
        st = apply_probe(Some(&st), &cfg, 1, 100, 0);
        st = apply_probe(Some(&st), &cfg, 1, 100, 0);
        assert_eq!(st.health, Health::Starting);
    }

    #[test]
    fn apply_probe_start_period_protects_and_success_promotes_immediately() {
        let cfg = hc(1, 60);
        // Inside the window, even with retries=1, a failure does not condemn.
        let st = apply_probe(None, &cfg, 1, 10, 0);
        assert_eq!(st.health, Health::Starting);
        // But a success promotes right away — the window is a license to fail,
        // not a delay.
        let st = apply_probe(Some(&st), &cfg, 0, 11, 0);
        assert_eq!(st.health, Health::Healthy);
        // Past the window, the same failure condemns.
        let st = apply_probe(Some(&st), &cfg, 1, 61, 0);
        assert_eq!(st.health, Health::Unhealthy);
    }

    #[test]
    fn health_probe_argv_kills_itself() {
        let a = health_probe_argv("curl -f localhost", 7);
        assert_eq!(a[0], "/bin/sh");
        assert_eq!(a[1], "-c");
        assert!(a[2].contains("curl -f localhost &"));
        // Deadline in tenths of a second, whatever the tick turns out to be.
        assert!(a[2].contains("-ge 70"), "{}", a[2]);
        assert!(a[2].contains("kill -9 $__p"));
        // The probe is reaped by the shell that started it, and its code is the
        // wrapper's code — `wait $__p` last, nothing after it.
        assert!(a[2].trim_end().ends_with("wait $__p"), "{}", a[2]);
        // No watchdog subshell and no trap: the signal between two shells is what
        // got lost when the probe finished fast.
        assert!(!a[2].contains("trap"), "{}", a[2]);
    }

    /// Runs the wrapper for real, in the host's `/bin/sh`. What the string test
    /// above cannot see and the E2E run measured: a probe that ends at once must
    /// return at once — it used to wait out the whole timeout — its exit code must
    /// survive, and one that overruns must be killed near the deadline.
    #[test]
    fn health_probe_wrapper_returns_fast_keeps_the_code_and_kills_at_the_deadline() {
        use std::time::{Duration, Instant};
        let run = |cmd: &str, timeout: u64| {
            let a = health_probe_argv(cmd, timeout);
            let t = Instant::now();
            let st = std::process::Command::new(&a[0])
                .arg(&a[1])
                .arg(&a[2])
                .status()
                .expect("/bin/sh runs");
            (st, t.elapsed())
        };
        for _ in 0..5 {
            let (st, took) = run("true", 5);
            assert!(st.success());
            assert!(
                took < Duration::from_secs(2),
                "a fast probe waited {took:?}"
            );
        }
        let (st, _) = run("exit 7", 5);
        assert_eq!(st.code(), Some(7));
        let (st, took) = run("sleep 30", 1);
        assert!(!st.success(), "an overrunning probe must fail");
        assert!(
            took >= Duration::from_millis(900) && took < Duration::from_secs(4),
            "killed at {took:?}, not near the 1s deadline"
        );
    }

    #[test]
    fn status_only_shows_health_of_a_running_container() {
        let mut c = Container::new(
            "id".into(),
            "t".into(),
            "img".into(),
            v(&["sh"]),
            "max".into(),
        );
        c.status = Status::Running;
        c.health_state = Some(HealthState {
            health: Health::Unhealthy,
            failing_streak: 3,
            last_exit: 1,
            checked_unix: 0,
        });
        assert!(fmt_status_of(&c, Some(90)).contains("(unhealthy)"));
        // Stopped, the last verdict stops being asserted: it would be treating as
        // present an observation that is no longer being made.
        c.status = Status::Stopped;
        assert_eq!(fmt_status_of(&c, None), "Exited (0)");
    }

    /// A running process whose mounts were never seen finished does not read as
    /// a plain «Up» (issue #793): the column says so for as long as entering it
    /// is refused, and not a moment after the incarnation ends.
    #[test]
    fn a_container_still_mounting_is_not_shown_as_plain_up() {
        let me = std::process::id() as i32;
        let mut c = Container::new(
            "id".into(),
            "t".into(),
            "img".into(),
            v(&["sh"]),
            "max".into(),
        );
        c.status = Status::Running;
        c.pid = Some(me);
        c.pid_starttime = delonix_node::proc_starttime(me);
        c.mount_pending = true;
        assert_eq!(fmt_status_of(&c, Some(90)), "Up About a minute (mounting)");
        c.mount_pending = false;
        assert_eq!(fmt_status_of(&c, Some(90)), "Up About a minute");
        // A dead record that kept the mark is not «mounting».
        c.mount_pending = true;
        c.pid = None;
        assert!(!fmt_status_of(&c, None).contains("mounting"));
    }

    /// The off-by-one this column shipped with, found live: `cmd_run`'s
    /// initial launch emits `"create"`, never `"start"` — a naive
    /// `count("start") - 1` therefore undercounted every container by
    /// exactly one restart the moment it was ACTUALLY restarted once.
    #[test]
    fn restart_counts_does_not_subtract_one_because_run_never_emits_start() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        delonix_node::events::emit(root, "container", "create", "c1", "c1", None);
        let counts = super::restart_counts(root);
        assert_eq!(
            counts.get("c1").copied().unwrap_or(0),
            0,
            "create on its own is not a restart"
        );

        let first = Some(super::FIRST_START);
        delonix_node::events::emit(root, "container", "start", "c1", "c1", first);
        assert_eq!(super::restart_counts(root).get("c1"), None);

        delonix_node::events::emit(root, "container", "stop", "c1", "c1", None);
        delonix_node::events::emit(root, "container", "die", "c1", "c1", Some("exit=137"));
        delonix_node::events::emit(root, "container", "start", "c1", "c1", None);
        let counts = super::restart_counts(root);
        assert_eq!(counts.get("c1").copied().unwrap_or(0), 1);

        delonix_node::events::emit(root, "container", "stop", "c1", "c1", None);
        delonix_node::events::emit(root, "container", "start", "c1", "c1", None);
        let counts = super::restart_counts(root);
        assert_eq!(counts.get("c1").copied().unwrap_or(0), 2);
    }

    /// Each container's count is independent — a `start` on `c2` must not
    /// bleed into `c1`'s row.
    #[test]
    fn restart_counts_are_per_container() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        delonix_node::events::emit(root, "container", "create", "c1", "c1", None);
        delonix_node::events::emit(root, "container", "create", "c2", "c2", None);
        delonix_node::events::emit(root, "container", "start", "c2", "c2", None);
        let counts = super::restart_counts(root);
        assert_eq!(counts.get("c1").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("c2").copied().unwrap_or(0), 1);
    }
}

#[cfg(test)]
mod isolation_verdict_tests {
    use super::isolation_verdict;

    #[test]
    fn a_named_namespace_on_a_host_that_does_not_filter_is_refused_with_its_code() {
        let e = isolation_verdict("teama", Some(false), false).unwrap_err();
        assert_eq!(e.number(), 6305);
        assert_eq!(delonix_model::exitcode::for_error(&e), 69);
    }

    #[test]
    fn the_valve_turns_the_refusal_back_into_a_warning() {
        assert!(isolation_verdict("teama", Some(false), true).is_ok());
    }

    #[test]
    fn nothing_is_refused_when_the_host_filters_or_cannot_be_asked() {
        assert!(isolation_verdict("teama", Some(true), false).is_ok());
        assert!(isolation_verdict("teama", None, false).is_ok());
    }

    #[test]
    fn the_default_namespace_is_never_refused() {
        assert!(isolation_verdict("default", Some(false), false).is_ok());
        assert!(isolation_verdict("", Some(false), false).is_ok());
    }
}

#[cfg(test)]
mod attach_kept_tests {
    use super::*;

    fn record_of(pid: Option<i32>, starttime: Option<u64>) -> Container {
        let mut c = Container::new(
            "0798aaaabbbbcccc".into(),
            "n736-worker2".into(),
            "kindest/node".into(),
            vec!["/sbin/init".into()],
            "64M".into(),
        );
        c.pid = pid;
        c.pid_starttime = starttime;
        c.status = Status::Running;
        c
    }

    /// #798: the start that reported a failure is not the only thing that may
    /// be running. A record naming a live process keeps its network.
    #[test]
    fn a_live_process_keeps_its_network_after_a_failed_start() {
        let me = std::process::id() as i32;
        let rec = Some(record_of(Some(me), delonix_node::proc_starttime(me)));
        assert!(live_owner(&rec).is_some());
    }

    #[test]
    fn without_a_live_process_the_attach_is_undone() {
        assert!(live_owner(&None).is_none(), "no record");
        assert!(live_owner(&Some(record_of(None, None))).is_none(), "no pid");
        // A recycled pid: alive, but not the process the record started.
        let me = std::process::id() as i32;
        let other_start = delonix_node::proc_starttime(me).map(|t| t + 1);
        assert!(
            live_owner(&Some(record_of(Some(me), other_start))).is_none(),
            "recycled pid"
        );
    }
}

#[cfg(test)]
mod ps_default_listing_tests {
    use super::*;

    /// `container ps` without `-a` lists what `docker ps` lists: running and
    /// paused. The old rule hid only `Failed`/`Crashed`, so `Stopped` (a `stop`,
    /// or an exit with 0) stayed in the default listing.
    #[test]
    fn only_running_and_paused_are_listed_without_all() {
        assert!(listed_without_all(&Status::Running));
        assert!(listed_without_all(&Status::Paused));
        for hidden in [
            Status::Created,
            Status::Stopped,
            Status::Failed(3),
            Status::Crashed,
        ] {
            assert!(
                !listed_without_all(&hidden),
                "{hidden:?} must need -a to be listed"
            );
        }
    }
}

#[cfg(test)]
mod rm_force_tests {
    use super::rm_force_skips;
    use delonix_model::Error;

    #[test]
    fn only_a_not_found_target_is_skipped_and_only_with_force() {
        let gone = Error::coded(4101, Error::NotFound("container: x".into()));
        // `rm -f x` of an absent x: nothing to do, exit 0 (docker/podman).
        assert!(rm_force_skips(true, Some(&gone)));
        // Without `-f` the absence stays an error (exit 4), as in docker.
        assert!(!rm_force_skips(false, Some(&gone)));
        // The target exists: remove it as before.
        assert!(!rm_force_skips(true, None));
        // Any other failure to find it (an ambiguous name, a broken store)
        // must not be swallowed by `-f`.
        assert!(!rm_force_skips(
            true,
            Some(&Error::Invalid("ambiguous".into()))
        ));
    }
}

#[cfg(test)]
mod rm_namespace_tests {
    use super::{find, resolve_rm_query};
    use delonix_compute::Container;
    use delonix_state::Store;

    fn ns_container(id: &str, name: &str, ns: &str) -> Container {
        let mut c = Container::new(
            id.to_string(),
            name.to_string(),
            "img".to_string(),
            vec!["sh".to_string()],
            "64M".to_string(),
        );
        c.namespace = ns.to_string();
        c
    }

    /// DEF-002: a BARE name shared across two namespaces is ambiguous to `find`
    /// (it refuses and lists both). `rm --namespace <ns> <name>` must resolve the
    /// one in that namespace — the symmetric counterpart of `ps -n`. Without the
    /// fix the only handle on a non-`default` container was its id.
    #[test]
    fn namespace_disambiguates_a_shared_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save(&ns_container("1111aaaa1111aaaa", "db", "default"))
            .unwrap();
        store
            .save(&ns_container("2222bbbb2222bbbb", "db", "team"))
            .unwrap();

        // Bare "db" is ambiguous on its own.
        assert!(
            find(&store, "db").is_err(),
            "a shared name must stay ambiguous"
        );

        // --namespace team qualifies it to the right record.
        let q = resolve_rm_query(&store, "db", Some("team"));
        assert_eq!(q, "team/db");
        assert_eq!(find(&store, &q).unwrap().id, "2222bbbb2222bbbb");

        // --namespace default picks the other one.
        let q = resolve_rm_query(&store, "db", Some("default"));
        assert_eq!(find(&store, &q).unwrap().id, "1111aaaa1111aaaa");
    }

    /// --namespace is a hint for bare names only: an id stays node-wide (the
    /// qualified form would not resolve, so it falls back to the raw token), and
    /// an already-qualified `<ns>/<name>` or a missing --namespace is untouched.
    #[test]
    fn namespace_leaves_ids_and_qualified_forms_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save(&ns_container("2222bbbb2222bbbb", "db", "team"))
            .unwrap();

        // An id with a redundant --namespace still resolves to the container.
        let q = resolve_rm_query(&store, "2222bbbb2222bbbb", Some("team"));
        assert_eq!(q, "2222bbbb2222bbbb");
        assert_eq!(find(&store, &q).unwrap().name, "db");

        // No --namespace, and an explicit slash, are passed through verbatim.
        assert_eq!(resolve_rm_query(&store, "db", None), "db");
        assert_eq!(
            resolve_rm_query(&store, "team/db", Some("other")),
            "team/db"
        );
    }
}

#[cfg(test)]
mod run_arg_parity_tests {
    //! Docker/Podman parity for the `run`/`create`/`exec` positional split:
    //! every token after the image/container is the command, even when it
    //! begins with `-` and collides with a delonix flag. See the
    //! `image_command`/`id_command` field docs and `strip_leading_separator`.
    use super::{ContainerCmd, RunArgs};
    use crate::{Cli, Cmd};
    use clap::Parser;

    fn run_image_command(argv: &[&str]) -> (String, Vec<String>) {
        split_run_image_command(argv).expect("the split accepts this image")
    }

    /// The fallible form, for the cases that assert the REFUSAL of an image that
    /// begins with `-`.
    fn split_run_image_command(argv: &[&str]) -> super::Result<(String, Vec<String>)> {
        let cli = Cli::try_parse_from(argv).expect("parses");
        match cli.cmd {
            Cmd::Container {
                action: ContainerCmd::Run(args) | ContainerCmd::Create(args),
            } => RunArgs::split_image_command(args.image_command),
            _ => panic!("not container run/create"),
        }
    }

    /// THE OTHER REGRESSION GUARD, and the one that cost a network round trip.
    /// A mistyped flag used to be taken as the IMAGE: `run --no-such-flag`
    /// went to `registry-1.docker.io` asking for
    /// `library/--no-such-flag:latest` and failed naming an image, when
    /// what was misspelled was a flag. Docker and Podman both answer `unknown
    /// flag` without touching the network. Measured on 0.1.2; see
    /// `refuse_leading_dash_operand`.
    #[test]
    fn a_mistyped_flag_is_not_taken_as_the_image() {
        for argv in [
            ["delonix", "container", "run", "--no-such-flag"],
            ["delonix", "container", "create", "--no-such-flag"],
        ] {
            let err = split_run_image_command(&argv)
                .expect_err("an image beginning with `-` has to be refused");
            let msg = err.to_string();
            assert!(
                msg.contains("--no-such-flag"),
                "the refusal has to NAME the token: {msg}"
            );
            assert!(
                msg.contains("image"),
                "the refusal has to say which operand it is about: {msg}"
            );
        }
    }

    /// The guard is on the leading character, not on a `--` prefix: an unknown
    /// SHORT flag and a bare `-` reach the positional too, and are refused.
    ///
    /// `-p` does NOT work as a probe here, and the first version of this test
    /// used it: `-p` is one of `run`'s own flags, so clap refuses it for a
    /// missing value BEFORE the positional exists and `try_parse_from` never
    /// returns a value. The probe has to be a token clap does not recognise.
    #[test]
    fn an_unknown_short_flag_is_not_taken_as_the_image_either() {
        for token in ["-Z", "-"] {
            assert!(
                split_run_image_command(&["delonix", "container", "run", token]).is_err(),
                "'{token}' reaches the positional and has to be refused"
            );
        }
    }

    /// THE REGRESSION GUARD. `run <img> --config=X` used to have `--config`
    /// stolen by `run`'s own `--config` flag; now it is the container's command.
    #[test]
    fn a_container_flag_after_the_image_is_the_command_not_a_run_flag() {
        let (image, command) = run_image_command(&[
            "delonix",
            "container",
            "run",
            "otel/collector",
            "--config=/c.yaml",
        ]);
        assert_eq!(image, "otel/collector");
        assert_eq!(command, ["--config=/c.yaml"]);
    }

    /// `run`'s own flags still work when placed BEFORE the image (as in Docker).
    #[test]
    fn run_flags_before_the_image_still_parse() {
        let (image, command) = run_image_command(&[
            "delonix",
            "container",
            "run",
            "--name",
            "x",
            "alpine:3.19",
            "echo",
            "hi",
        ]);
        assert_eq!(image, "alpine:3.19");
        assert_eq!(command, ["echo", "hi"]);
    }

    /// The `--` separator still works and is consumed (not passed as argv[0]).
    #[test]
    fn a_leading_double_dash_in_the_command_is_consumed() {
        let (image, command) = run_image_command(&[
            "delonix",
            "container",
            "run",
            "alpine:3.19",
            "--",
            "-n",
            "x",
        ]);
        assert_eq!(image, "alpine:3.19");
        assert_eq!(command, ["-n", "x"]);
    }

    /// A SECOND `--` (a genuine argument) survives — only the separator is dropped.
    #[test]
    fn strip_leading_separator_drops_only_the_first_double_dash() {
        assert_eq!(
            super::strip_leading_separator(vec!["--".into(), "--".into(), "x".into()]),
            vec!["--".to_string(), "x".to_string()]
        );
        assert_eq!(
            super::strip_leading_separator(vec!["a".into()]),
            vec!["a".to_string()]
        );
        assert!(super::strip_leading_separator(vec![]).is_empty());
    }
}

#[cfg(test)]
mod volumes_from_tests {
    fn mount(source: &str, target: &str) -> delonix_compute::Mount {
        serde_json::from_value(serde_json::json!({
            "source": source, "target": target, "readonly": false
        }))
        .unwrap()
    }

    /// `--volumes-from` copies resolved mounts; admission must see a named
    /// volume as a volume and a host path as a host bind.
    #[test]
    fn copied_mounts_are_judged_as_the_specs_they_were() {
        let root = std::path::Path::new("/var/lib/delonix");
        let specs = super::volumes_from_specs(
            &[
                mount(
                    "/var/lib/delonix/volumes/pgdata/_data",
                    "/var/lib/postgresql",
                ),
                mount("/etc/kubernetes/pki", "/pki"),
                mount("/var/lib/delonix/volumes/odd", "/x"),
            ],
            root,
        );
        assert_eq!(
            specs,
            vec![
                "pgdata:/var/lib/postgresql".to_string(),
                "/etc/kubernetes/pki:/pki".to_string(),
                "/var/lib/delonix/volumes/odd:/x".to_string(),
            ]
        );
    }
}

#[cfg(test)]
mod rename_tests {
    use delonix_compute::Container;

    fn c(id: &str, name: &str, ns: &str) -> Container {
        let mut c = Container::new(
            id.into(),
            name.into(),
            "alpine".into(),
            vec![],
            "64M".into(),
        );
        c.namespace = ns.into();
        c
    }

    /// A rename is judged within the container's own namespace.
    #[test]
    fn a_rename_is_refused_only_by_a_name_in_its_namespace() {
        let all = vec![
            c("a1", "db", "teamA"),
            c("b1", "db", "teamB"),
            c("cafe01", "x", "teamA"),
        ];
        assert!(super::name_taken_in(&all, "teamA", "db", "w1"));
        assert!(
            !super::name_taken_in(&all, "teamC", "db", "w1"),
            "free in teamC"
        );
        assert!(
            !super::name_taken_in(&all, "teamA", "cafe", "w1"),
            "an id prefix is not a name"
        );
        assert!(
            !super::name_taken_in(&all, "teamA", "db", "a1"),
            "its own name"
        );
    }
}

#[cfg(test)]
mod wait_tests {
    fn ev(action: &str, id: &str, detail: Option<&str>) -> delonix_node::events::Event {
        serde_json::from_value(serde_json::json!({
            "ts": 1, "kind": "container", "action": action, "id": id, "name": "n",
            "detail": detail,
        }))
        .unwrap()
    }

    /// `wait` on a `--rm` container answers the code its supervisor recorded.
    #[test]
    fn the_exit_of_a_removed_container_is_read_from_its_last_die_event() {
        let events = vec![
            ev("die", "c1", Some("exit=1")),
            ev("start", "c1", None),
            ev("die", "c1", Some("exit=3")),
            ev("die", "c2", Some("exit=9")),
        ];
        assert_eq!(super::exit_from_events(&events, "c1"), Some(3));
        assert_eq!(super::exit_from_events(&events, "c3"), None);
    }
}

/// ADR-0123 D1: a flat `kind: Container` and the Pod shape `manifest convert`
/// writes for it run with the same options.
#[cfg(test)]
mod flat_to_pod_tests {
    use super::{doc_run_opts, flat_to_pod_shape, pod_member_run_opts, FlatToPod};
    use crate::cmd::manifest::ManifestDoc;

    /// The flat documents `examples/` carried before they were converted, and
    /// one more for the fields none of them wrote.
    const FLAT: &str = r#"
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata:
  name: full-flat
  namespace: default
  labels: { tier: frontend }
spec:
  image: nginx:alpine
  detach: true
  command: ["nginx", "-g", "daemon off;"]
  entrypoint: /docker-entrypoint.sh
  user: "101:101"
  hostname: full-flat-host
  restartPolicy: on-failure:3
  addHost: ["legacy-api:10.0.0.9", "legacy-db:10.0.0.9", "other:10.0.0.10"]
  labels: ["tier=frontend", "team=platform"]
  network: app-net
  ports: ["127.0.0.1:18080:80", "18443:443/tcp", "19000-19002:9000-9002", "8125/udp"]
  expose: 80
  networkAlias: [web, frontend]
  knows: [peer]
  netBps: 10mbit
  netBurst: 20mbit
  memory: 256M
  cpus: "0.5"
  cpuWeight: "200"
  cpuset: "0"
  ioWeight: "100"
  cgroupParent: { name: app-tier, memoryMax: "1073741824", cpus: "2", pidsMax: "512" }
  readOnly: true
  capDrop: ["ALL"]
  capAdd: ["NET_BIND_SERVICE"]
  securityOpt: ["no-new-privileges"]
  userns: true
  volumes: ["app-data:/var/lib/app", "/etc/hostname:/etc/host-name:ro", "app-data:/srv:rw"]
  tmpfs: ["/tmp", "/run/cache"]
  env: ["TZ=Africa/Luanda", "LOG_LEVEL=info"]
  secret: [app-secret]
  secretFiles: false
  ulimit: ["nofile=1024:2048"]
  sysctl: ["net.core.somaxconn=1024"]
  logDriver: json
---
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: full-grouped }
spec:
  image: nginx:alpine
  command: ["nginx", "-g", "daemon off;"]
  entrypoint: /docker-entrypoint.sh
  user: "101"
  restartPolicy: always
  labels: ["tier=frontend"]
  resources: { memory: 256M, cpus: "0.5", cgroupParent: { name: app-tier-grouped, cpus: "2" } }
  network: { name: app-net, ports: ["18081:80"], expose: 80, alias: [web-grouped], knows: [peer], rateBps: 10mbit, rateBurst: 20mbit }
  security: { readOnly: true, capAdd: ["NET_BIND_SERVICE"], capDrop: ["ALL"], securityOpt: ["no-new-privileges"], userns: true }
  storage: { volumes: ["app-data:/var/lib/app"], tmpfs: ["/tmp"] }
  env: { vars: ["TZ=Africa/Luanda"], secrets: [app-secret], secretFiles: true }
  limits: { ulimit: ["nofile=1024:2048"], sysctl: ["net.core.somaxconn=1024"], devices: ["/dev/null:/dev/fuse-demo"] }
---
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: env-map }
spec:
  image: busybox:latest
  command: ["sleep", "infinity"]
  env: { POSTGRES_USER: app, PORT: 8080 }
---
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: minimal }
spec: { image: alpine:3.20 }
---
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: demo-app }
spec: { image: busybox:latest, command: ["sh", "-c", "sleep 3600"], config: [app-tuning], configFiles: true }
---
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: rest }
spec:
  image: busybox:latest
  network: app-net
  privileged: true
  hostPid: true
  hostIpc: true
  apparmor: my-profile
  selinux: "system_u:system_r:container_t:s0:c1,c2"
  devices: ["/dev/fuse"]
  gpus: all
  knows: []
  restartPolicy: unless-stopped
---
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: unconfined }
spec: { image: busybox:latest, apparmor: unconfined, restartPolicy: on-failure }
"#;

    fn docs() -> Vec<ManifestDoc> {
        serde_yaml::Deserializer::from_str(FLAT)
            .map(|d| serde::Deserialize::deserialize(d).unwrap())
            .collect()
    }

    /// The options with the spellings that differ and mean the same made
    /// one: a port range is its ports, `:rw` is the default, `/tcp` too, and
    /// labels and hosts are sets.
    fn normal(opts: delonix_compute::RunOpts) -> serde_json::Value {
        let mut v = serde_json::to_value(opts).unwrap();
        let list = |v: &serde_json::Value| -> Vec<String> {
            v.as_array()
                .map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect())
                .unwrap_or_default()
        };
        let mut ports: Vec<String> = list(&v["ports"])
            .iter()
            .flat_map(|p| delonix_sdn::expand_publish_range(p).unwrap())
            .map(|p| format!("{:?}", delonix_sdn::parse_publish_addr(&p).unwrap()))
            .collect();
        ports.sort();
        v["ports"] = serde_json::json!(ports);
        let vols: Vec<String> = list(&v["volumes"])
            .iter()
            .map(|x| x.strip_suffix(":rw").unwrap_or(x).to_string())
            .collect();
        v["volumes"] = serde_json::json!(vols);
        for set in ["labels", "add_host"] {
            let mut s: Vec<String> = list(&v[set]);
            s.sort();
            s.dedup();
            v[set] = serde_json::json!(s);
        }
        v
    }

    #[test]
    fn a_flat_container_runs_the_same_as_its_pod() {
        let all = docs();
        assert_eq!(all.len(), 7);
        for flat in all {
            let name = flat.metadata.name.clone();
            let flat_opts = doc_run_opts(&flat).unwrap();
            let FlatToPod::Pod { spec, labels } = flat_to_pod_shape(&flat).unwrap() else {
                panic!("{name}: kept");
            };
            // What the Pod does with them by design, read off the spec: the
            // network, the published HTTP port, the rate on the pod's veth,
            // and the labels, which `create_pod` takes from `metadata`.
            let net = spec
                .get("network")
                .and_then(|v| v.as_str())
                .unwrap_or("private");
            assert_eq!(net, flat_opts.net, "{name}: network");
            let expose = spec.get("expose").and_then(|v| v.as_u64());
            assert_eq!(expose, flat_opts.expose.map(u64::from), "{name}: expose");
            let bps = spec.get("netBps").and_then(|v| v.as_str());
            assert_eq!(bps, flat_opts.net_bps.as_deref(), "{name}: netBps");
            let mut meta: Vec<String> = flat
                .metadata
                .labels
                .iter()
                .chain(&labels)
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            meta.sort();
            meta.dedup();
            let mut want_labels = flat_opts.labels.clone();
            want_labels.sort();
            want_labels.dedup();
            assert_eq!(meta, want_labels, "{name}: labels");

            let pod: delonix_compute::pod::PodSpec =
                serde_yaml::from_value(serde_yaml::Value::Mapping(spec)).unwrap();
            let mut member = pod_member_run_opts(&name, flat.metadata.namespace.clone(), pod, "ns")
                .unwrap_or_else(|e| panic!("{name}: {e}"))
                .remove(0);
            // The rest must be the same, but for what being a member is: its
            // name, the pod's netns, the background, the pod's own labels.
            assert_eq!(member.name.as_deref(), Some(format!("{name}-c0").as_str()));
            assert_eq!(member.pod.as_deref(), Some("ns"));
            let mut want = flat_opts;
            want.hostname.get_or_insert_with(|| name.clone());
            for o in [&mut member, &mut want] {
                o.name = None;
                o.net = String::new();
                o.pod = None;
                o.detach = true;
                o.expose = None;
                o.net_bps = None;
                o.net_burst = None;
                o.labels.clear();
            }
            assert_eq!(normal(member), normal(want), "{name}");
        }
    }

    /// A field with no Pod key keeps the document as it was, named.
    #[test]
    fn a_field_with_no_pod_key_keeps_the_container_and_says_which() {
        let doc: ManifestDoc = serde_yaml::from_str(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: { name: x }\nspec: { image: a, user: app, envFile: [./.env], detect: true, entrypoint: '', network: host, detach: false }\n",
        )
        .unwrap();
        let FlatToPod::Kept(fields) = flat_to_pod_shape(&doc).unwrap() else {
            panic!("converted");
        };
        let keys: Vec<&str> = fields
            .iter()
            .map(|f| f.split(':').next().unwrap())
            .collect();
        assert_eq!(
            keys,
            [
                "entrypoint",
                "envFile",
                "user",
                "network",
                "detach",
                "detect"
            ],
            "{fields:?}"
        );
        for net in ["none", "container:db"] {
            let doc: ManifestDoc = serde_yaml::from_str(&format!(
                "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: {{ name: x }}\nspec: {{ image: a, network: '{net}' }}\n"
            ))
            .unwrap();
            assert!(
                matches!(flat_to_pod_shape(&doc).unwrap(), FlatToPod::Kept(_)),
                "{net}"
            );
        }
    }
}

/// The text of the units `container activate --install-units` writes, and the
/// refusals that run before a byte of it is written (ADR-0129 F5a).
///
/// Pinned, like the timer units in `system.rs`, because the units ARE the
/// contract: the socket holds the port while the workload is stopped and the
/// service's `ExecStartPre` is the only thing standing between a client's
/// connection and a backend that has not come up.
#[cfg(test)]
mod activation_unit_tests {
    use super::*;

    #[test]
    fn the_socket_holds_the_port_and_accepts_nothing_itself() {
        assert_eq!(
            activation_socket_unit_text("container", "web", "127.0.0.1:8080"),
            "# Written by `delonix container activate web --install-units`.\n\
             # Revert: delonix container activate web --uninstall-units\n\
             [Unit]\n\
             Description=Delonix activation socket for web\n\
             \n\
             [Socket]\n\
             ListenStream=127.0.0.1:8080\n\
             Accept=no\n\
             \n\
             [Install]\n\
             WantedBy=sockets.target\n"
        );
    }

    /// `Accept=no` is not a detail: with `Accept=yes` systemd would hand the
    /// service one ACCEPTED connection per instance, and `systemd-socket-proxyd`
    /// needs the LISTENING descriptor — the spike measured this pair working,
    /// and it is the pair that serves a client whose SYN is already queued.
    #[test]
    fn the_service_calls_the_verb_and_only_then_proxies() {
        let text = activation_proxy_unit_text(
            "delonix-activate-web",
            "container",
            "web",
            "/usr/local/bin/delonix",
            "/usr/lib/systemd/systemd-socket-proxyd",
            "127.0.0.1:19880",
            60,
            300,
        );
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            lines,
            vec![
                "[Unit]",
                "Description=Delonix activation of web: start it on the first packet, then proxy",
                "Requires=delonix-activate-web.socket",
                "After=delonix-activate-web.socket",
                "",
                "[Service]",
                "ExecStartPre=/usr/local/bin/delonix container activate web --timeout 60",
                "ExecStart=/usr/lib/systemd/systemd-socket-proxyd --exit-idle-time=300s 127.0.0.1:19880",
                "KillMode=process",
                "TimeoutStartSec=90s",
            ]
        );
    }

    /// systemd's own `TimeoutStartSec` would otherwise kill the readiness wait
    /// at its default 90s whatever `--timeout` says — a workload given 300s to
    /// come up would be cut off at 90 and the client would see the proxy fail
    /// for a reason that is nowhere in the verb's output.
    #[test]
    fn the_start_budget_follows_the_timeout_instead_of_systemds_default() {
        let text =
            activation_proxy_unit_text("s", "container", "n", "d", "p", "127.0.0.1:1", 300, 10);
        assert!(
            text.contains("--timeout 300\n") && text.contains("TimeoutStartSec=330s\n"),
            "{text}"
        );
    }

    #[test]
    fn a_name_that_is_not_unit_safe_cannot_name_a_template() {
        assert_eq!(activation_stem("web"), "delonix-activate-web");
        assert_eq!(activation_stem("api.v2_1"), "delonix-activate-api.v2_1");
        // `@` would make `delonix-activate-kk@default.socket` a TEMPLATE
        // instance, which systemd resolves against a `delonix-activate-kk@.socket`
        // that does not exist — the unit would simply never start.
        assert_eq!(activation_stem("kk@default"), "delonix-activate-kk-default");
        assert!(!activation_stem("a/b c").contains(['/', ' ']));
    }

    /// Sanitising is what makes the collision possible, so the refusal is
    /// asserted on the very pair sanitising merges.
    #[test]
    fn two_names_that_sanitise_onto_one_unit_are_refused() {
        let names = ["kk@default", "kk-default", "web"];
        assert_eq!(
            activation_stem_collision("kk@default", names.iter().copied()),
            Some("kk-default".to_string())
        );
        assert_eq!(
            activation_stem_collision("web", names.iter().copied()),
            None,
            "a name that collides with nothing but itself is not a collision"
        );
    }

    /// One tcp port, or a refusal that says which of the three reasons it is.
    #[test]
    fn the_proxy_forwards_to_exactly_one_published_port() {
        let one = activation_published("web", &["127.0.0.1:19880:80".to_string()]).unwrap();
        assert_eq!(one.endpoint(), "127.0.0.1:19880");
        assert_eq!((one.index, one.cont_port.as_str()), (0, "80"));
        // A udp publish is not a backend a socket proxy can splice.
        let none = activation_published("web", &["19880:80/udp".to_string()]);
        assert!(
            format!("{}", none.unwrap_err()).contains("no tcp port"),
            "a udp-only publish leaves nothing to forward to"
        );
        let two = activation_published(
            "web",
            &[
                "127.0.0.1:19880:80".to_string(),
                "127.0.0.1:19881:443".to_string(),
            ],
        );
        assert!(
            format!("{}", two.unwrap_err()).contains("exactly one"),
            "two published ports must not silently become one"
        );
    }

    /// The swap writes the address into the socket's `ListenStream` AND the
    /// proxy's target, so a spec that does not name one is refused instead of
    /// being given the engine's default: inventing `127.0.0.1` for a record
    /// that may have bound `0.0.0.0` would narrow a published service to
    /// loopback in the course of a command about idle memory, and inventing
    /// `0.0.0.0` would do the opposite.
    #[test]
    fn a_publish_with_no_address_is_refused_rather_than_guessed() {
        let bare = activation_published("web", &["19880:80".to_string()]);
        assert!(
            format!("{}", bare.unwrap_err()).contains("does not say which address"),
            "the one case where the record genuinely does not know"
        );
    }

    /// The swap keeps the address and the container port, and changes exactly
    /// the host port — the index is what makes it leave a second, non-tcp
    /// publish alone.
    #[test]
    fn the_swap_moves_the_host_port_and_nothing_else() {
        let ports = vec![
            "127.0.0.1:53:53/udp".to_string(),
            "127.0.0.1:19880:80".to_string(),
        ];
        let p = activation_published("web", &ports).unwrap();
        assert_eq!(p.index, 1, "the tcp mapping, not the first spec");
        assert_eq!(republish_on(&p, 32767), "127.0.0.1:32767:80");
    }

    /// The ledger, not the live socket. An ACTIVATED workload is stopped most
    /// of the time, so its private port binds freely right now — handing that
    /// same port to a second workload would make the two collide only once both
    /// happened to be awake.
    #[test]
    fn a_sleeping_workloads_ports_are_still_spoken_for() {
        let mut sleeping = Container::new(
            "a1b2c3d4e5f60718".into(),
            "a".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        sleeping.ports = vec!["127.0.0.1:32767:80".to_string()];
        sleeping.activation_public = Some("127.0.0.1:19880".to_string());
        let mut plain = Container::new(
            "b1b2c3d4e5f60718".into(),
            "b".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        plain.ports = vec!["127.0.0.1:8080:80".to_string()];
        let reserved = reserved_host_ports([&sleeping, &plain].into_iter());
        assert!(
            reserved.contains(&32767) && reserved.contains(&19880),
            "both ends of a swap are spoken for, not just the published one: {reserved:?}"
        );
        assert!(reserved.contains(&8080));
        assert!(!reserved.contains(&80), "80 is the CONTAINER port");
    }

    /// The ACTIVATION cell's emptiness is information: a dash is «has not opted
    /// in», which is what keeps a reclaim pass away from it.
    #[test]
    fn the_activation_cell_says_opted_in_or_dash() {
        let mut c = Container::new(
            "a1b2c3d4e5f60718".into(),
            "a".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        assert_eq!(fmt_activation(&c), "-");
        c.activation_public = Some("127.0.0.1:19880".to_string());
        assert_eq!(fmt_activation(&c), "127.0.0.1:19880");
        c.activation_public = None;
        for port in ["8080", "8443"] {
            c.pod_activation.push(delonix_compute::ActivatedPort {
                public: format!("0.0.0.0:{port}"),
                before: String::new(),
                now: String::new(),
            });
        }
        assert_eq!(fmt_activation(&c), "0.0.0.0:8080,0.0.0.0:8443");
        assert!(reserved_host_ports([&c].into_iter()).contains(&8443));
    }
}
