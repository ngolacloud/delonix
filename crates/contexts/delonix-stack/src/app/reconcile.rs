//! **The declarative reconciler** — decides what has to change for the machine
//! to match the manifest, and decides it WITHOUT touching the machine.
//!
//! Until this module existed, `stack apply` only ever created: a resource that
//! already existed printed `already exists, nothing to do` and the command
//! returned 0. Changing the image in the manifest and re-applying did nothing
//! and reported success — the declarative twin of the dishonest reporting the
//! v0.37.0 audit removed from the imperative CLI, and worse here, because the
//! user changed the file on purpose and that intent was thrown away.
//!
//! # Why this is a pure function
//!
//! [`plan`] takes an already-read snapshot of both sides and returns a list of
//! [`Change`]. It never opens a store, never runs a command, never needs a
//! namespace or a privilege. That is what makes the interesting cases — a field
//! removed from the manifest, a resource owned by another stack, a change that
//! cannot be applied hot — testable as plain data, in milliseconds, with no
//! host state. Same discipline as `conditions::conditions_for`,
//! `vmbridge::bridge_plan` and `vm::resolve_vm_defaults`.
//!
//! # Field names are the ones the user typed
//!
//! [`Desired::fields`] and [`Actual::fields`] are keyed by the **manifest**
//! field name (`image`, `ports`, `restartPolicy`), never by the internal record
//! name (`memory_max`, `restart_policy`). The plan is read by whoever wrote the
//! YAML; naming a field they cannot find in their own file makes the diff
//! useless. Each Kind's module owns the translation.
//!
//! # Three-way, not two-way
//!
//! Comparing desired against actual cannot distinguish «the user deleted this
//! field from the manifest» from «this field was never ours». A two-way diff
//! has to pick one and is wrong in half the cases: either it keeps reverting
//! settings a human made with `container update`, or it never honours a removal.
//!
//! So the last spec we applied is kept on the resource itself (the
//! `delonix.io/last-applied` annotation — the mechanism `kubectl` uses, in the
//! place `kubectl` puts it) and the rule becomes:
//!
//! | in manifest | on machine | in last-applied | verdict |
//! |---|---|---|---|
//! | yes | differs | — | converge to the manifest |
//! | no | present | yes | **we** set it and it is gone from the file → revert |
//! | no | present | no | never ours → leave it alone |
//!
//! A resource with no `last-applied` at all (adopted, or created by hand) falls
//! into the last row for every field: the first apply only ever adds.

use crate::kinds as k;
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

/// State-versioning primitives (ADR-0090/0099) live in `delonix-model` so the
/// node API shares the exact counter rule and annotation keys without an
/// interface→context edge (ADR-0099 §1). Re-exported so every call site in this
/// crate and in the CLI keeps reaching them as `reconcile::*`, unchanged.
pub use delonix_model::versioning::{
    decode_last_applied, desired_annotations, encode_last_applied, next_generation,
    observed_generation_entry, version_annotations, GENERATION, LAST_APPLIED, OBSERVED_GENERATION,
    STORED_VERSION,
};

/// Label carrying the stack that owns a resource. Membership derived from a
/// label, with no registry of its own, is the idiom this repo already uses for
/// pods (`pod::POD_LABEL`) and compose projects
/// (`compose::COMPOSE_PROJECT_LABEL`) — and the reason is the same: a second
/// registry drifts out of sync with the thing it describes.
pub const STACK_LABEL: &str = "delonix.io/stack";
/// Annotation naming manifest fields that another actor owns, so the diff leaves
/// them alone (ADR-0088 A5) — e.g. `spec.replicas` when a control plane scales.
/// A comma-separated list of field names as the diff sees them. Absent (the
/// normal case) changes nothing: the ignore set is empty and every field is
/// compared, exactly as before this annotation existed.
pub const IGNORE_FIELDS: &str = "delonix.io/ignore-fields";
/// Annotation marking a resource as protected. The author writes it on the
/// manifest; the engine persists it as a LABEL of the same name on the record
/// (the uniform channel ownership already travels on), and reads it back into
/// [`Actual::protect`]. A protected resource is never a `Delete` candidate —
/// `destroy` and `--prune` leave it alone and SAY so (ADR-0088 A5). Absent (the
/// normal case) leaves every removal path exactly as it was.
pub const PROTECT: &str = "delonix.io/protect";
/// Label marking a resource as created by a declarative apply.
pub const MANAGED_BY: &str = "delonix.io/managed-by";

/// Write the whole apply stamp into a record's annotations map in one call: the
/// [`LAST_APPLIED`] fingerprint AND the ADR-0090 version counters, so a Kind's
/// stamp cannot persist one without the other. The previous generation and
/// last-applied are read from the SAME map before it is overwritten, so the map
/// passed in must be the record's CURRENT annotations. `kind` resolves the
/// `storedVersion` off the catalog, so the caller need not know its apiVersion.
pub fn stamp_annotations(
    annotations: &mut BTreeMap<String, String>,
    fields: &BTreeMap<String, String>,
    kind: &str,
) {
    let encoded = encode_last_applied(fields);
    let version = crate::kinds::facts(kind)
        .map(|f| f.api_version)
        .unwrap_or("");
    // Version first — it reads the PREVIOUS last-applied out of the map, which the
    // next line overwrites.
    for (k, v) in version_annotations(annotations, &encoded, version) {
        annotations.insert(k, v);
    }
    annotations.insert(LAST_APPLIED.to_string(), encoded);
}

/// [`stamp_annotations`] for a record written through an annotation DELTA — the
/// `&[(key, Option<value>)]` shape `*Store::set_metadata` takes. `prev` is the
/// record's CURRENT annotations, which the caller loads (the stores merge a
/// delta and never hand the previous state back), so the generation can be read
/// from it. Returns the four entries to apply: the three ADR-0090 version
/// annotations and [`LAST_APPLIED`].
pub fn stamp_annotation_delta(
    prev: &BTreeMap<String, String>,
    fields: &BTreeMap<String, String>,
    kind: &str,
) -> Vec<(String, Option<String>)> {
    let encoded = encode_last_applied(fields);
    let version = crate::kinds::facts(kind)
        .map(|f| f.api_version)
        .unwrap_or("");
    let mut out: Vec<(String, Option<String>)> = version_annotations(prev, &encoded, version)
        .into_iter()
        .map(|(k, v)| (k, Some(v)))
        .collect();
    out.push((LAST_APPLIED.to_string(), Some(encoded)));
    out
}

/// What a resource in the manifest asks for.
#[derive(Debug, Clone)]
pub struct Desired {
    pub kind: String,
    pub name: String,
    /// Manifest-named field → normalized value. Only fields the Kind knows how
    /// to compare belong here; a field nobody can read back off the machine
    /// would show as a permanent difference.
    pub fields: BTreeMap<String, String>,
    /// Whether this Kind converges in this version. `false` means «this Kind is
    /// still ensure-present» — the plan SAYS so rather than omitting the
    /// resource, because a plan that hides a resource reads as «no changes».
    pub converges: bool,
    /// Whether a stack can OWN this resource.
    ///
    /// `false` for shared, content-addressed things — an `Image` is the clear
    /// case: the same `nginx:alpine` backs every stack on the host, so stamping
    /// it for one and pruning it when that one stops declaring it would pull the
    /// image out from under the others. Docker treats images as shared cache
    /// rather than owned resources, and so does this.
    ///
    /// A non-ownable resource is never adopted (it has no owner by design, so
    /// «unowned» is not a state to fix) and never a deletion candidate.
    pub ownable: bool,
}

/// What is actually on the machine.
#[derive(Debug, Clone)]
pub struct Actual {
    pub kind: String,
    pub name: String,
    pub fields: BTreeMap<String, String>,
    /// Value of [`STACK_LABEL`], if any.
    pub owner: Option<String>,
    /// Decoded [`LAST_APPLIED`], if any.
    pub last_applied: Option<BTreeMap<String, String>>,
    /// Whether the record carries the [`PROTECT`] label. A protected resource is
    /// never a `Delete` candidate — `--prune` and `destroy` leave it alone and SAY
    /// so (ADR-0088 A5). `false` (the default for a resource with no such label)
    /// changes nothing.
    pub protect: bool,
}

/// What will happen to one resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Does not exist yet.
    Create,
    /// Exists, is not owned by any stack, and will be taken over (stamped and
    /// converged). This is what removes the need for a separate `import`
    /// command — the resource is identified by name, which is the only identity
    /// a manifest ever gives it.
    Adopt,
    /// Converges without recreating and without changing the PID.
    Update,
    /// Needs to be destroyed and recreated. Refused unless explicitly asked for.
    Replace,
    /// Converges by a STOP and a START of the same resource, with nothing
    /// destroyed (ADR-0012): the PID changes, so it is not an [`Action::Update`],
    /// and the disk survives, so it is not an [`Action::Replace`]. Disruptive,
    /// not destructive — refused unless the operator authorises the downtime.
    Reboot,
    /// Already matches.
    NoOp,
    /// Owned by this stack, gone from the manifest.
    Delete,
    /// Owned by ANOTHER stack — never touched.
    Conflict,
    /// Present, and this Kind does not converge yet in this version.
    NotConverged,
}

impl Action {
    /// Whether this action changes anything on the machine. Drives the
    /// `--detailed-exitcode` contract and the `changed` field of `-o json`.
    pub fn is_change(self) -> bool {
        matches!(
            self,
            Action::Create
                | Action::Adopt
                | Action::Update
                | Action::Replace
                | Action::Reboot
                | Action::Delete
        )
    }

    /// The one-character marker in the rendered plan.
    pub fn marker(self) -> &'static str {
        match self {
            Action::Create => "+",
            Action::Adopt => "+~",
            Action::Update => "~",
            Action::Replace => "-/+",
            Action::Reboot => "~↻",
            Action::NoOp => "=",
            Action::Delete => "-",
            Action::Conflict => "✗",
            Action::NotConverged => "!",
        }
    }
}

/// One field that differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldDiff {
    pub field: String,
    /// Value on the machine (`None` = absent).
    pub from: Option<String>,
    /// Value the manifest asks for (`None` = the manifest dropped it).
    pub to: Option<String>,
    /// Whether this field converges without recreating the resource.
    pub hot: bool,
    /// Whether this field converges by a stop and a start of the resource,
    /// keeping its disk (ADR-0012). Never `true` together with `hot`.
    /// Omitted from the JSON when `false`, so a reader of an older payload
    /// sees exactly what it saw before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reboot: bool,
}

/// The decision for one resource.
#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub kind: String,
    pub name: String,
    pub action: Action,
    /// Set when the action needs justifying (which field forces a replace, who
    /// owns a conflicting resource). Never a generic sentence — the point is to
    /// name the cause.
    ///
    /// **Stays in English, always.** It is part of the `-o json` payload, and
    /// ADR-0005's whole point is that machine-readable output does not change
    /// with the locale. The human rendering is composed separately, from the
    /// structured fields below — which is exactly why they exist as data and not
    /// only as a baked sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// On `Replace`: every field that cannot converge live. All of them, not
    /// just the first — someone editing the manifest to avoid a recreation needs
    /// the whole list, and learning them one run at a time is the kind of
    /// drip-feed that makes people stop reading output.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cold_fields: Vec<String>,
    /// On `Reboot`: every field that needs the stop and the start. Same
    /// «all of them, not just the first» rule as `cold_fields`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reboot_fields: Vec<String>,
    /// On `Conflict`: the stack that already owns this resource.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Prerequisites this resource needs and the host does not have — the
    /// difference between «exists» and «exists and works».
    ///
    /// Until this field, that difference was unsayable in a plan: `conditions.rs`
    /// computed them and only the END of an `apply` printed them, so a user
    /// learned that their NFS volume does not actually mount AFTER creating it,
    /// and only if the apply got that far. A plan that says `+ Volume/media`
    /// and nothing else is not wrong, it is just not the whole truth.
    ///
    /// Only the FAILING ones are carried: a list of satisfied prerequisites is
    /// noise, and noise in a plan is what makes people stop reading it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<crate::condition::Condition>,
    pub diffs: Vec<FieldDiff>,
    /// Convenience for consumers: `action.is_change()` as the reconciler sets
    /// it. `stack plan` without `--prune` clears it on a `Delete`, which the
    /// apply it pairs with keeps — the plan answers for the same flags.
    pub changed: bool,
    /// The digest of this document's plan, for the Kinds whose plan is
    /// decided from a remote provider's state (ADR-0059 D4). `stack apply
    /// --plan-digest` refuses when it no longer matches.
    #[serde(rename = "planDigest", skip_serializing_if = "Option::is_none")]
    pub plan_digest: Option<String>,
}

impl Change {
    fn new(kind: &str, name: &str, action: Action) -> Self {
        Change {
            kind: kind.to_string(),
            name: name.to_string(),
            action,
            reason: None,
            cold_fields: Vec::new(),
            reboot_fields: Vec::new(),
            owner: None,
            conditions: Vec::new(),
            diffs: Vec::new(),
            changed: action.is_change(),
            plan_digest: None,
        }
    }
    fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

/// Fields that converge WITHOUT recreating the resource, per Kind.
///
/// **This table is a promise, and it must match what the converge step can
/// actually do.** Listing a field here that the executor cannot apply hot turns
/// a clean `Replace` into an `Update` that fails halfway — strictly worse than
/// declaring the replace up front. Every entry below is backed by a real code
/// path that was already there and already tested:
///
/// - `Container`: `cmd::container::cmd_update` (`--publish-add/-rm`,
///   `--volume-add/-rm`, `--memory`, `--cpus`, `--net-rate/-burst`). It
///   reconfigures the live dataplane and the live cgroup, so the PID does not
///   change — the difference of substance between this engine and Docker.
///   `network` is deliberately NOT here: `cmd_update` only connects and
///   disconnects ADDITIONAL networks, it cannot move a container's primary one.
/// - `Volume`: `VolumeStore::set_quota`.
/// - `Network`: `NetworkStore::add_overlay_peer`.
fn hot_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        // `credentials` is the declared login REFERENCE (ADR-0048 D4), bookkeeping
        // on the record: changing it never touches the process.
        k::CONTAINER => &[
            "ports",
            "volumes",
            "memory",
            "cpus",
            "netBps",
            "netBurst",
            "credentials",
        ],
        // `alertPct` joins `quota` as bookkeeping on the record. `parent` does
        // NOT: a share is a subdirectory of the volume it names, so repointing
        // it means a different directory and the bytes already written stay in
        // the old one — cold, which turns it into a refused `Replace` rather
        // than a silent move.
        // `reclaimPolicy` is a label too: it changes what a later `--prune`
        // does, never the data.
        // ADR-0137: every reconciled field of a Pipeline is bookkeeping on the
        // record — there is no live process to reconfigure, because a run is
        // short-lived by design (the daemonless guardrail, objection 1). Without
        // this arm the Kind would be create-only in SILENCE, which is the defect
        // `kind: Node` had and the parity test could not see. `interval` (F3)
        // rewrites the timer's unit, which systemd reloads; still nothing
        // resident to restart.
        k::PIPELINE => &["mode", "proposeTo", "steps", "interval"],
        // ADR-0141. Every reconciled field of a ComputePlacement is bookkeeping
        // on the record for the same reason as a Pipeline's: the Kind decides
        // and never creates (D1(a)), so there is nothing live anywhere for a
        // changed field to reconfigure. An edited destination list or latency
        // budget is answered by re-measuring at the next apply — from F3 on —
        // and in F1 by rewriting the record. Without this arm the Kind would be
        // create-only in SILENCE, which the parity test is there to catch.
        //
        // The names are the RECORD's compared fields
        // (`RECONCILED_COMPUTE_PLACEMENT_FIELDS`), not the spec's blocks — a hot
        // field has to be one of the compared ones or nothing ever reports it as
        // changed, which `hot_fields_are_a_subset_of_the_compared` refuses.
        //
        // `targetKind` and `targetRef` are NOT hot. They name the resource the
        // decision was made ABOUT; pointing them somewhere else makes the
        // evidence in the record evidence about a different resource, with its
        // own CPU and memory request, so a headroom reading taken for the old
        // one would be reported as if it answered the new one. That is a
        // `Replace`, and D9 is the text it has to print.
        k::COMPUTE_PLACEMENT => &["strategy", "destinations", "headroom", "residency"],
        k::VOLUME => &["quota", "alertPct", "reclaimPolicy", "labels"],
        // `objectstorage::converge_doc` re-materializes WHOLE, so the fields
        // that are bookkeeping on the record — the endpoint a consumer reads,
        // the region, the referenced Secret — and the two quota ceilings (set
        // idempotently on an identity that already exists) converge in place.
        //
        // `backend` and `uid` do NOT, and used to. The record is the ONLY handle
        // the node keeps on the S3 identity this engine provisioned:
        // `objectstorage::Rm` removes the gateway user only when
        // `backend == cephRgw` and the record still carries its `uid`.
        // Re-materializing a CHANGED one overwrites that handle, so the previous
        // identity stays live on the gateway with its keys and nothing on the
        // node can name it again. Measured 2026-12-08 against a seeded `cephRgw`
        // record: `backend: cephRgw → external` planned as a live update, applied
        // 0, printed `uid: loja → ∅`, dropped `uid` from the record and left the
        // generated `secret/<name>-s3` behind with no user; `bucket rm` then
        // answered «record only — the external store and its Secret are left as
        // they were», which is true of the external store and silently false of
        // the identity.
        //
        // Same reasoning as `Volume`'s `parent` above: a re-point whose
        // predecessor cannot be reached afterwards is COLD, which turns a silent
        // move into a refusal. `bucket` stays hot — the old bucket keeps the same
        // owner and the same keys, and a tenant's objects are outside this
        // engine's ownership (ADR-0081, the reason this Kind's `teardown` is
        // false).
        k::OBJECT_STORAGE => &[
            "bucket",
            "endpoint",
            "region",
            "credentialsSecret",
            "maxSize",
            "maxObjects",
        ],
        // Measured on PVE 9.2.2 against a running container before being
        // declared: `memory` and `swap` land in its cgroup at once, `cores` in
        // its cpuset a few seconds later, and nothing is left pending. `image`,
        // `entrypoint`, `env` and `network` stay cold (ADR-0058, plan 63
        // slice 4). `rootfs` is grow-only, see `grow_only_fields`.
        k::SYSTEM_CONTAINER => &["memory", "swap", "cores"],
        // The only things about a VM that change without recreating it: its
        // labels and its declared login reference, both bookkeeping on the
        // record, and its published ports, recorded at once and published
        // from the next boot (ADR-0130 D1). Every other compared field
        // defines the machine, and stays a refused `Replace` — which discards
        // the disk.
        k::VM => &["labels", "credentials", "ports"],
        k::NETWORK => &["peers", "nodeRanges", "labels"],
        // Fetching a ref destroys nothing — an image is shared cache, so its
        // whole comparable surface converges without recreating anything.
        k::IMAGE => &["ref", "digest"],
        // `apply_fw_doc` replaces the whole direction in place, with no restart.
        // `target`/`direction` stay cold: they identify WHICH direction of WHICH
        // container the policy governs, so changing one leaves the old target's
        // rules exactly where they were.
        k::FIREWALL_POLICY => &["defaultPolicy", "rules", "scope"],
        // The proxy's config is COLLECTIVE and `httproute::converge_all`
        // recomposes ALL of it, so every comparable field converges without
        // destroying anything — `rules` by SIGHUP (same PID, no downtime),
        // `entrypoints`/`tls` by restarting the proxy, which `converge_all` now
        // does instead of warning that it did not.
        //
        // **This arm was MISSING, and its absence made three things false at
        // once**: no field was hot, so every change planned as `Replace`; the
        // `Replace` needs a teardown a collective config cannot give per
        // document; and the `converge_all` arm in `stack.rs` was therefore
        // unreachable. Meanwhile `RECONCILED_HTTPROUTE_FIELDS` documented
        // «everything converges hot». The table is a promise — this is it being
        // kept.
        k::HTTP_ROUTE | k::INGRESS => &["entrypoints", "tls", "rules", "hosts", "pool"],
        // `service::apply_one` fully overwrites the registry entry on every
        // apply — same "converges without recreating anything" shape as
        // `Image`'s ref/digest just above.
        // The apply layer writes a Secret in place; nothing is recreated.
        k::SECRET => &["keys", "fingerprint"],
        // A Config is the cleartext sibling of a Secret and converges the same
        // way: its key NAMES and a content fingerprint of its values. The apply
        // layer writes it in place; nothing is recreated.
        k::CONFIG => &["keys", "fingerprint"],
        // ADR-0066 D1: the VIP fields rewrite the record and the holder's
        // dataplane; nothing is recreated (a moved VIP says so out loud).
        k::SERVICE => &["matchLabels", "port", "type", "vip", "readiness", "publish"],
        // A pull source is a record and a timer (ADR-0021): rewriting the record
        // and reinstalling the timer destroys nothing — the mirror and the
        // stack it reconciles stay where they are.
        k::GITOPS_SOURCE => &[
            "url",
            "ref",
            "path",
            "interval",
            "secretRef",
            "knownHostsRef",
            "signedCommitsRequired",
            "trustedKeysRef",
            "automated",
            "allow",
            "prune",
            "maximumDeletes",
            "protectedResources",
            "kinds",
            "stack",
            "driftPolicy",
        ],
        // An apply that died mid-way is finished by applying again: the
        // record's ledger says where it stopped, and the provider adopts what
        // the dead process staged (ADR-0059 D4). Every other field of a
        // gateway stays cold — the appliance has no update in place.
        k::NETWORK_GATEWAY => &["applied"],
        // Every compared field of a tunnel converges live, and the arm that
        // does it was ALREADY in `stack::converge_and_stamp`
        // (`tunnel::converge_doc` -> `apply_one`): the record is rewritten,
        // the old provider agent signalled, the new one spawned, same name.
        // A tunnel has no identity to destroy — the agent IS the resource.
        //
        // **This arm was MISSING**, the same way `HTTP_ROUTE`'s was above and
        // with the same three consequences, only reported from the other end:
        // no field was hot, so EVERY edit planned as `Replace` and `apply`
        // refused with «does not converge live: provider — pass `--replace`»
        // (reported live against a `cloudflare` tunnel being switched), which
        // made a Gateway look like something you create once and may never
        // change. `converge_and_stamp`'s `k::GATEWAY` arm was unreachable the
        // whole time, and `RECONCILED_TUNNEL_FIELDS` documented four compared
        // fields whose only convergence path was destroy-and-recreate.
        k::GATEWAY => &["provider", "localPort", "hostname", "insecureSkipTlsVerify"],
        // A subnet's gateway and DHCP ranges are written in place
        // (ADR-0063 D2), and an IPAM gateway entry left away from its subnet's
        // gateway is put back by the apply's repair (`gatewayEntries`, N18);
        // which subnets exist (`subnets`, their CIDRs) and the IPAM
        // controller (`ipam`) stay cold.
        k::NETWORK_ZONE => &[
            "applied",
            "reservations",
            "dns",
            "subnetSettings",
            "gatewayEntries",
        ],
        // `ippool::apply_one` overwrites the definition and keeps the leases.
        k::IPPOOL => &["addresses", "announce", "interface"],
        // `ipaddress::apply_one` re-reserves and rewrites the record in place: a
        // changed `address`/`pool`/`owner` converges without a recreate.
        k::IP_ADDRESS => &["address", "pool", "owner"],
        // A Snapshot has NO live field, and that is the decision.
        //
        // `snapshot::apply_one` re-points by calling `backend_remove(prev)` — it
        // DELETES the existing snapshot — and then takes the new one. While
        // `targetKind`/`targetName`/`snapshotName` were live, a one-word edit to a
        // manifest was planned as `~ Snapshot/<name>  targetName: db → other`,
        // reported `1 to update`, and destroyed the only backup of `db` with exit 0.
        // Measured on the real binary, 2026-12-05: 123 B before, nothing after.
        //
        // That is the operation `Action::Replace` exists for — "destroyed and
        // recreated. Refused unless explicitly asked for" — so the three fields are
        // cold and the re-point now needs `--replace Snapshot/<name>`. It is the same
        // judgement already made for `VOLUME`'s `parent` a few lines above, and for a
        // WEAKER reason: repointing a share orphans bytes, while repointing a Snapshot
        // deletes them. A snapshot is also the thing an operator reaches for after
        // every other mistake, so destroying one in silence removes the recovery path
        // itself.
        //
        // `alertPct`-style bookkeeping would be live if a Snapshot had any; it has
        // none, so the list is empty rather than absent — see
        // `every_field_of_a_snapshot_is_cold`, which says so on purpose, because a
        // Kind missing from this table is create-only by accident rather than by
        // decision.
        k::SNAPSHOT => &[],
        // The use of a pool is two numbers in a record; the pool itself is
        // never recreated by the engine.
        k::STORAGE_POOL => &["maxRatio", "alertPct"],
        // Every comparable field of `policy.json` converges hot: `apply_one`
        // (in `cmd::policy`) rewrites the whole file, which needs no restart
        // of anything — the ceiling just takes effect on the next admission.
        k::RUNTIME_POLICY => &[
            "mode",
            "denyPrivileged",
            "denyHostNetwork",
            "denyLatestTag",
            "allowedRegistries",
            "denyDevicePassthrough",
            "allowedPassthroughDevices",
            "denyLatestVmImage",
            "allowedImageUrlHosts",
            "denyLibvirtXmlOverlay",
            // The four below were compared and NOT listed here, so turning
            // the private-egress guard on in an applied manifest planned a
            // `Replace` of a singleton that has no teardown — refused, and
            // the guard stayed off. `cmd::policy::RECONCILED_RUNTIME_POLICY_
            // FIELDS` must equal this list; a test there keeps it so.
            "allowedSourcePrefixes",
            "allowSourceCheckOptOut",
            "denyPrivateEgress",
            "allowedEgressPrefixes",
            "workloadSecurity",
        ],
        // Every field a node record compares. `node::apply_one` merges into the stored
        // record and writes the WHOLE file once, in place: there is nothing to destroy
        // and nothing to recreate — a node is the machine, not a resource this engine
        // creates, and its `ownable: false` says so already.
        //
        // Absent from this table every field fell to the `_ => &[]` default below, which
        // is `Replace`, and so `kind: Node` was create-only. Measured on the real binary
        // (2026-12-05): a declarative cordon — `spec.schedulable: false`, the Kind's
        // whole reason for existing — planned `-/+ Node/n1 — does not converge live:
        // schedulable` and was refused unless the operator passed `--replace Node/n1`,
        // a flag whose own help says it destroys and recreates the resource. A relabel
        // did the same.
        //
        // It also left the DX-5004 remedy unexecutable, which is how this was found:
        // ADR-0117 refuses a region change while the node holds data and names the way
        // out — cordon, drain the data off, relabel — and the first and last of those
        // three steps were themselves refused by the planner.
        k::NODE => &[
            "schedulable",
            "unschedulableReason",
            "taints",
            "overcommit",
            "labels",
        ],
        _ => &[],
    }
}

/// The STATIC update class of one field of one Kind — the machine-readable
/// classification ADR-0088 A1 adds, read by the diff (here) and emitted into the
/// published schema as `x-delonix-update` (phase 2b-ii). "Static" because it is a
/// property of the `(Kind, field)` pair alone; the RESTART class is per-resource
/// and lives in [`Facts`] (a backend decides it), so it is not here.
///
/// This is the ONE place the diff consults for a field's static class;
/// [`hot_fields`] and [`grow_only_fields`] are its documented backing data (each
/// entry carries WHY it is what it is). A field named in neither is [`Replace`].
///
/// [`Replace`]: UpdateClass::Replace
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateClass {
    /// Converges in place, same PID (ADR-0088 `live`). Backing: [`hot_fields`].
    Live,
    /// Converges live only when it GROWS up to a ceiling (ADR-0088 `live`,
    /// grow-only); a shrink is a [`Replace`]. Backing: [`grow_only_fields`].
    ///
    /// [`Replace`]: UpdateClass::Replace
    GrowOnly,
    /// Does not converge in place — a change is a `Replace` (ADR-0088 `replace`),
    /// refused unless authorised. The safe default for any unlisted field.
    Replace,
}

/// The single static classifier (ADR-0088 A1). Every `(Kind, field)` maps to
/// exactly one [`UpdateClass`]; an unlisted field is [`UpdateClass::Replace`].
pub fn update_class(kind: &str, field: &str) -> UpdateClass {
    if hot_fields(kind).contains(&field) {
        UpdateClass::Live
    } else if grow_only_fields(kind).contains(&field) {
        UpdateClass::GrowOnly
    } else {
        UpdateClass::Replace
    }
}

/// Fields that converge live only when they GROW, per Kind: a number the
/// provider can raise in place and never lower.
///
/// - `SystemContainer.rootfs`: the Proxmox node grows a container's root
///   volume on a running container (`PUT …/resize`, measured on PVE 9.2.2)
///   and refuses to shrink it. A smaller size is a recreate, so it plans as a
///   `Replace` that `--replace` has to authorise, like any other cold field.
fn grow_only_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        k::SYSTEM_CONTAINER => &["rootfs"],
        _ => &[],
    }
}

/// Whether one field change converges live: a hot field always does, a
/// grow-only field when both sides are numbers and it does not shrink.
pub fn is_hot_change(kind: &str, field: &str, from: Option<&str>, to: Option<&str>) -> bool {
    match update_class(kind, field) {
        UpdateClass::Live => true,
        UpdateClass::Replace => false,
        UpdateClass::GrowOnly => matches!(
            (
                from.and_then(|v| v.parse::<u64>().ok()),
                to.and_then(|v| v.parse::<u64>().ok()),
            ),
            (Some(f), Some(t)) if t >= f
        ),
    }
}

/// The hot table, for the per-Kind tests that have to assert their own half of
/// the promise. Reading it is the only way a module can check that what it
/// declares comparable is also something the executor can apply — and those
/// tests live in the crates that own the executors, so this cannot be
/// `#[cfg(test)]` here.
pub fn hot_fields_for(kind: &str) -> &'static [&'static str] {
    hot_fields(kind)
}

/// What the plan knows about a resource that is NOT one of its fields — read
/// off the machine by the module that owns the Kind, and handed in as data so
/// [`plan_with_facts`] stays a pure function.
///
/// It exists for the VM (ADR-0012, ADR-0068): whether a vCPU change is free, a
/// reboot or a recreate depends on whether the VM runs, on the ceiling it was
/// created with and on what its backend can redefine across a reboot — none of
/// which is something a manifest declares, so none of it can be a compared
/// field without becoming a permanent difference.
///
/// An empty `Facts` (the [`Default`]) changes nothing: every Kind without facts
/// plans exactly as [`plan`] always did.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// `Some(true)` = running, `Some(false)` = stopped (a reboot costs nothing:
    /// the change lands in the record and the next start uses it — ADR-0012
    /// question 4), `None` = unknown or paused, which is planned as running: a
    /// gate asked for in vain is cheaper than downtime nobody authorised.
    pub running: Option<bool>,
    /// Fields that converge by a stop and a start without losing the disk. Per
    /// RESOURCE and not per Kind, because it is the backend that decides: a
    /// Cloud Hypervisor VM's `network` is rebuilt from its record at boot,
    /// while a Proxmox node keeps its own NIC config and would boot the old one.
    pub reboot: BTreeSet<String>,
    /// Fields that converge LIVE when they grow up to a ceiling (ADR-0068 D9) —
    /// vCPUs and memory with hotplug headroom. Only honoured while running.
    pub live_growth: BTreeMap<String, LiveGrowth>,
    /// Fields compared by VALUE through a parser rather than as strings, so
    /// `2G` and `2048M` are the same memory and never a difference.
    pub numeric: BTreeMap<String, fn(&str) -> Option<u64>>,
}

/// A field that grows live up to `ceiling`, in the units `parse` returns.
#[derive(Debug, Clone, Copy)]
pub struct LiveGrowth {
    pub ceiling: u64,
    pub parse: fn(&str) -> Option<u64>,
}

/// How one field change converges — the cost model ADR-0012 adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Convergence {
    /// In place, same PID.
    Hot,
    /// Stop + start, disk kept.
    Reboot,
    /// Destroy + recreate.
    Cold,
}

/// Classifies one field change. The SAME function decides in `plan` and in
/// `apply`, so the two can never disagree about what costs downtime.
pub fn classify(
    kind: &str,
    field: &str,
    from: Option<&str>,
    to: Option<&str>,
    facts: Option<&Facts>,
) -> Convergence {
    if is_hot_change(kind, field, from, to) {
        return Convergence::Hot;
    }
    if let Some(f) = facts {
        if f.running == Some(true) {
            if let Some(g) = f.live_growth.get(field) {
                if let (Some(a), Some(b)) = (
                    from.and_then(|v| (g.parse)(v)),
                    to.and_then(|v| (g.parse)(v)),
                ) {
                    if b > a && b <= g.ceiling {
                        return Convergence::Hot;
                    }
                }
            }
        }
        if f.reboot.contains(field) {
            return Convergence::Reboot;
        }
    }
    Convergence::Cold
}

/// Whether two values of one field are the same thing. Strings, unless the
/// facts name a parser for the field. Public so `drift` compares with the
/// SAME rule the plan uses: `1G` and `1024M` are one memory in both, or the
/// plan says «nothing to do» while drift stays red forever.
pub fn same_value(field: &str, a: &str, b: &str, facts: Option<&Facts>) -> bool {
    if a == b {
        return true;
    }
    match facts.and_then(|f| f.numeric.get(field)) {
        Some(parse) => matches!((parse(a), parse(b)), (Some(x), Some(y)) if x == y),
        None => false,
    }
}

fn field_diff(
    kind: &str,
    field: &str,
    from: Option<&String>,
    to: Option<&String>,
    facts: Option<&Facts>,
) -> FieldDiff {
    let class = classify(
        kind,
        field,
        from.map(String::as_str),
        to.map(String::as_str),
        facts,
    );
    FieldDiff {
        field: field.to_string(),
        from: from.cloned(),
        to: to.cloned(),
        hot: class == Convergence::Hot,
        reboot: class == Convergence::Reboot,
    }
}

/// Computes the three-way diff of one resource.
fn diff_fields(
    kind: &str,
    desired: &Desired,
    actual: &Actual,
    facts: Option<&Facts>,
    ignore: &BTreeSet<String>,
) -> Vec<FieldDiff> {
    let empty = BTreeMap::new();
    let last = actual.last_applied.as_ref().unwrap_or(&empty);
    let keys: BTreeSet<&String> = desired
        .fields
        .keys()
        .chain(actual.fields.keys())
        .chain(last.keys())
        .collect();
    let mut out = Vec::new();
    for key in keys {
        // A field another actor owns (`delonix.io/ignore-fields`): it is neither
        // converged towards nor reverted — the diff never sees it, so the whole
        // decision (Update/Replace/NoOp) is taken as if the manifest and the
        // machine agreed on it. An empty set (the default) skips nothing.
        if ignore.contains(key) {
            continue;
        }
        let d = desired.fields.get(key);
        let a = actual.fields.get(key);
        match (d, a) {
            // Present in the manifest and equal on the machine.
            (Some(d), Some(a)) if same_value(key, d, a, facts) => {}
            // Present in the manifest — converge to it (whether or not the
            // machine has it today).
            (Some(d), a) => out.push(field_diff(kind, key, a, Some(d), facts)),
            // Gone from the manifest. Revert it ONLY if we were the ones who
            // set it — otherwise it belongs to a human's `container update` or
            // to a default, and reverting it would be this tool fighting its
            // own user.
            (None, Some(a)) => {
                if last.contains_key(key) {
                    out.push(field_diff(kind, key, Some(a), None, facts));
                }
            }
            (None, None) => {}
        }
    }
    out
}

/// The stack the node API stamped on everything it applied before it passed the
/// stack's name (ADR-0106 D7): the CLI took it from the manifest's directory,
/// `<root>/node-api/manifests`. No stack may use it through the API.
pub const API_SHARED_STACK: &str = "manifests";

/// Set by the node API on the CLI it runs: see [`take_over`].
pub const TAKE_OVER_ENV: &str = "DELONIX_STACK_TAKES_OVER_SHARED";

/// Hands what carries [`API_SHARED_STACK`] to `owner`, only where the manifest
/// `declares` it by name. The rest keeps the mark, so neither `--prune` nor
/// `destroy` reaches what another project applied.
pub fn take_over(
    actual: &mut [Actual],
    owner: Option<&str>,
    declares: impl Fn(&str, &str) -> bool,
) {
    for a in actual {
        if a.owner.as_deref() == Some(API_SHARED_STACK) && declares(&a.kind, &a.name) {
            a.owner = owner.map(String::from);
        }
    }
}

/// Decides what has to change. Pure: both sides come in already read.
///
/// `stack` is the name that owns this apply; it is what separates «mine, gone
/// from the file, so remove it» from «someone else's, never touch it».
pub fn plan(desired: &[Desired], actual: &[Actual], stack: &str) -> Vec<Change> {
    plan_with_facts(desired, actual, stack, &BTreeMap::new(), &BTreeMap::new())
}

/// [`plan`], with what the owning modules read off the machine about each
/// resource, keyed by `(kind, name)` (see [`Facts`]). Still pure.
pub fn plan_with_facts(
    desired: &[Desired],
    actual: &[Actual],
    stack: &str,
    facts: &BTreeMap<(String, String), Facts>,
    ignore: &BTreeMap<(String, String), BTreeSet<String>>,
) -> Vec<Change> {
    let empty_ignore = BTreeSet::new();
    let mut out = Vec::new();
    for d in desired {
        let found = actual.iter().find(|a| a.kind == d.kind && a.name == d.name);
        let Some(a) = found else {
            out.push(Change::new(&d.kind, &d.name, Action::Create));
            continue;
        };
        // Owned by another stack: refuse before computing anything. Two stacks
        // converging the same resource would flap it between two shapes on
        // every apply, and neither owner would understand why.
        //
        // The reason does NOT name the other stack (ADR-0022): the node-scoped
        // Kinds share one registry, so a platform that runs one stack per tenant
        // over this engine would hand tenant B the name tenant A chose. What the
        // reader has to do about it is pick another name, and that does not need
        // the holder's name. The name stays in `owner`, which is the structured
        // field the owning caller reads, not the sentence the refusal prints.
        if let Some(owner) = &a.owner {
            if owner != stack {
                let mut c = Change::new(&d.kind, &d.name, Action::Conflict)
                    .with_reason("the name is taken by another stack".to_string());
                c.owner = Some(owner.clone());
                out.push(c);
                continue;
            }
        }
        if !d.converges {
            out.push(
                Change::new(&d.kind, &d.name, Action::NotConverged)
                    .with_reason("this Kind is ensure-present in this version"),
            );
            continue;
        }
        let f = facts.get(&(d.kind.clone(), d.name.clone()));
        let ig = ignore
            .get(&(d.kind.clone(), d.name.clone()))
            .unwrap_or(&empty_ignore);
        let diffs = diff_fields(&d.kind, d, a, f, ig);
        // A non-ownable resource is never «unowned and therefore to adopt»:
        // having no owner is its normal state, not something to fix.
        let unmanaged = d.ownable && a.owner.is_none();
        let cold: Vec<String> = diffs
            .iter()
            .filter(|x| !x.hot && !x.reboot)
            .map(|x| x.field.clone())
            .collect();
        let reboot: Vec<String> = diffs
            .iter()
            .filter(|x| x.reboot)
            .map(|x| x.field.clone())
            .collect();
        // A reboot of something that is not running costs nothing: the change
        // lands where the next start reads it, so it converges as an `Update`
        // (ADR-0012 question 4). The plan shows the difference, because the
        // action itself is what tells the operator the cost.
        let stopped = f.and_then(|f| f.running) == Some(false);
        let action = if !cold.is_empty() {
            Action::Replace
        } else if !reboot.is_empty() && !stopped {
            Action::Reboot
        } else if !diffs.is_empty() {
            Action::Update
        } else if unmanaged {
            Action::Adopt
        } else {
            Action::NoOp
        };
        let mut change = Change::new(&d.kind, &d.name, action);
        if action == Action::Replace {
            // Name every cold field, not just the first: the user fixing the
            // manifest to avoid a replace needs the whole list, and finding out
            // one field at a time across several runs is the kind of drip-feed
            // that makes people stop reading output.
            change = change.with_reason(format!("does not converge hot: {}", cold.join(", ")));
            change.cold_fields = cold;
        } else if action == Action::Reboot {
            change = change.with_reason(format!(
                "converges by a stop and a start, the disk kept: {}",
                reboot.join(", ")
            ));
            change.reboot_fields = reboot;
        } else if action == Action::Adopt {
            change = change.with_reason("exists and belongs to no stack — will be taken over");
        }
        change.diffs = diffs;
        out.push(change);
    }
    // Resources this stack owns that the manifest no longer declares. Anything
    // without our stamp is invisible here on purpose — an apply must never
    // consider deleting something it did not create.
    for a in actual {
        if a.owner.as_deref() != Some(stack) {
            continue;
        }
        // (A non-ownable resource never carries the label, so it never reaches
        // here — the guard above is what keeps shared content out of `--prune`.)
        if desired.iter().any(|d| d.kind == a.kind && d.name == a.name) {
            continue;
        }
        // Protected (`delonix.io/protect`): gone from the manifest, but `--prune`
        // and `destroy` must not remove it. It is NOT a `Delete` — it is a `NoOp`
        // that NAMES why, so the plan shows the resource was kept on purpose
        // rather than quietly dropping it from the output.
        if a.protect {
            // A record kept by its `reclaimPolicy: Retain` (a Volume, ADR-0123
            // D4) says so; the data stays until someone removes it by name.
            let reason = if a.fields.get("reclaimPolicy").map(String::as_str) == Some("Retain") {
                "reclaimPolicy: Retain — kept with its data, not pruned"
            } else {
                "protected by delonix.io/protect — not pruned"
            };
            out.push(Change::new(&a.kind, &a.name, Action::NoOp).with_reason(reason));
            continue;
        }
        out.push(
            Change::new(&a.kind, &a.name, Action::Delete)
                .with_reason("no longer declared in the manifest"),
        );
    }
    out
}

/// Counts per action, for the summary line and the exit code.
pub fn summary(changes: &[Change]) -> BTreeMap<&'static str, usize> {
    let mut m = BTreeMap::new();
    for c in changes {
        let key = match c.action {
            Action::Create => "create",
            Action::Adopt => "adopt",
            Action::Update => "update",
            Action::Replace => "replace",
            Action::Reboot => "reboot",
            Action::NoOp => "unchanged",
            Action::Delete => "delete",
            Action::Conflict => "conflict",
            Action::NotConverged => "not_converged",
        };
        *m.entry(key).or_insert(0) += 1;
    }
    m
}

/// Splits a comma-joined list field into what has to be ADDED and what has to be
/// REMOVED to get from `from` to `to`.
///
/// The converge step needs a delta, not two lists: `container update` speaks
/// `--publish-add`/`--publish-rm`, not «here is the new set». `None` on either
/// side means «no such field», which is an empty list.
///
/// Removals come out first for the caller to apply first — `cmd_update` already
/// orders its own operations that way, so that `--publish-rm 8080
/// --publish-add 8080:9000` works in a single call instead of colliding on a
/// port that is still taken.
pub fn list_delta(from: Option<&str>, to: Option<&str>) -> (Vec<String>, Vec<String>) {
    let split = |s: Option<&str>| -> BTreeSet<String> {
        s.unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(String::from)
            .collect()
    };
    let (a, b) = (split(from), split(to));
    let removed = a.difference(&b).cloned().collect();
    let added = b.difference(&a).cloned().collect();
    (removed, added)
}

/// The plan field that carries a document's own `metadata.labels`.
pub const LABELS_FIELD: &str = "labels";

/// Label keys the engine writes itself (ownership, management). A document
/// cannot set them and the `labels` field never reports them: they are how the
/// reconciler knows whose a resource is, not something a manifest declares.
pub const RESERVED_LABEL_PREFIX: &str = "delonix.io/";

/// `metadata.labels` as a plan field: the labels a document may own, as one
/// canonical JSON object (keys ordered). `None` when there are none — a
/// document that declares no labels says nothing about them, so labels put on
/// the resource by hand are left alone (three-way diff).
///
/// Both sides of the comparison come through here — the document's labels and
/// the record's — which is what keeps an unchanged manifest at zero
/// differences.
pub fn user_labels_field(labels: &BTreeMap<String, String>) -> Option<String> {
    let own: BTreeMap<&String, &String> = labels
        .iter()
        .filter(|(k, _)| !k.starts_with(RESERVED_LABEL_PREFIX))
        .collect();
    if own.is_empty() {
        return None;
    }
    serde_json::to_string(&own).ok()
}

/// What moving the `labels` field from `from` to `to` means for the record: a
/// key in `to` is set, a key only in `from` is removed (`None`). The shape the
/// stores' `set_metadata` takes — which merges, so the engine's own labels and
/// anything else on the record stay where they are.
pub fn labels_delta(from: Option<&str>, to: Option<&str>) -> Vec<(String, Option<String>)> {
    let parse = |raw: Option<&str>| -> BTreeMap<String, String> {
        raw.and_then(|r| serde_json::from_str(r).ok())
            .unwrap_or_default()
    };
    let (old, new) = (parse(from), parse(to));
    let mut out: Vec<(String, Option<String>)> = old
        .keys()
        .filter(|k| !new.contains_key(*k))
        .map(|k| (k.clone(), None))
        .collect();
    out.extend(new.into_iter().map(|(k, v)| (k, Some(v))));
    out.retain(|(k, _)| !k.starts_with(RESERVED_LABEL_PREFIX));
    out
}

#[cfg(test)]
mod tests {

    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// ADR-0106 D7: a stack takes over what it names among what the node API
    /// used to stamp for every project, and never deletes the rest.
    #[test]
    fn only_a_named_resource_leaves_the_shared_stack() {
        let owned = |name: &str, owner: &str| Actual {
            kind: "Volume".into(),
            name: name.into(),
            fields: Default::default(),
            owner: Some(owner.into()),
            last_applied: None,
            protect: false,
        };
        let mut actual = vec![
            owned("mine", API_SHARED_STACK),
            owned("theirs", API_SHARED_STACK),
            owned("other", "other"),
        ];
        take_over(&mut actual, Some("web"), |k, n| {
            k == "Volume" && n != "theirs"
        });
        let owners: Vec<_> = actual.iter().map(|a| a.owner.as_deref()).collect();
        assert_eq!(owners, [Some("web"), Some(API_SHARED_STACK), Some("other")]);
        let doomed: Vec<_> = plan(&[], &actual, "web")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(doomed, ["mine"]);
    }

    /// The generation counter (ADR-0090): `1` on first apply, bumped only when
    /// the applied spec changed, kept when it did not — and an unversioned record
    /// (no stored generation) starts at `0`, so its first stamp writes `1`.
    #[test]
    fn generation_bumps_only_when_the_applied_spec_changed() {
        // First apply: no previous last-applied at all -> generation 1.
        assert_eq!(next_generation(None, None, "la-v1"), 1);
        // Re-apply of the SAME spec: kept.
        assert_eq!(next_generation(Some("la-v1"), Some("1"), "la-v1"), 1);
        // A changed spec: bumped.
        assert_eq!(next_generation(Some("la-v1"), Some("1"), "la-v2"), 2);
        assert_eq!(next_generation(Some("la-v2"), Some("2"), "la-v3"), 3);
        // Unchanged spec but an unversioned record (migration): floor at 1.
        assert_eq!(next_generation(Some("la-v1"), None, "la-v1"), 1);
    }

    /// The MIGRATION (ADR-0090): a record written before this slice carries none
    /// of the three annotations. The first stamp reads it as unversioned and
    /// writes generation `1`, observedGeneration `1`, and the Kind's version —
    /// additively, nothing moved.
    #[test]
    fn an_unversioned_record_is_upgraded_by_the_next_stamp() {
        let mut ann = map(&[("some.other/label", "x")]); // no delonix.io/* version keys
        stamp_annotations(
            &mut ann,
            &map(&[("image", "nginx:1.27")]),
            crate::kinds::CONTAINER,
        );
        assert_eq!(ann.get(GENERATION).map(String::as_str), Some("1"));
        assert_eq!(ann.get(OBSERVED_GENERATION).map(String::as_str), Some("1"));
        assert_eq!(
            ann.get(STORED_VERSION).map(String::as_str),
            Some("compute.delonix.io/v1beta1")
        );
        assert!(ann.contains_key(LAST_APPLIED));

        // A second stamp with the SAME spec keeps generation 1 (ensure-present,
        // not a new version); observedGeneration tracks it.
        stamp_annotations(
            &mut ann,
            &map(&[("image", "nginx:1.27")]),
            crate::kinds::CONTAINER,
        );
        assert_eq!(ann.get(GENERATION).map(String::as_str), Some("1"));
        // A changed spec bumps both.
        stamp_annotations(
            &mut ann,
            &map(&[("image", "nginx:1.28")]),
            crate::kinds::CONTAINER,
        );
        assert_eq!(ann.get(GENERATION).map(String::as_str), Some("2"));
        assert_eq!(ann.get(OBSERVED_GENERATION).map(String::as_str), Some("2"));
    }

    fn desired(name: &str, fields: &[(&str, &str)]) -> Desired {
        Desired {
            kind: "Container".into(),
            name: name.into(),
            fields: map(fields),
            converges: true,
            ownable: true,
        }
    }

    fn actual(name: &str, fields: &[(&str, &str)], owner: Option<&str>) -> Actual {
        Actual {
            kind: "Container".into(),
            name: name.into(),
            fields: map(fields),
            owner: owner.map(String::from),
            last_applied: None,
            protect: false,
        }
    }

    /// An ignore map (`delonix.io/ignore-fields`) for one Container resource.
    fn ignoring(name: &str, fields: &[&str]) -> BTreeMap<(String, String), BTreeSet<String>> {
        let mut m = BTreeMap::new();
        m.insert(
            ("Container".to_string(), name.to_string()),
            fields.iter().map(|s| s.to_string()).collect(),
        );
        m
    }

    /// ADR-0088 A5: a resource that differs only in an IGNORED hot field plans no
    /// change — the field another actor owns is neither converged nor reverted.
    #[test]
    fn an_ignored_hot_field_that_differs_plans_no_change() {
        let d = [desired("web", &[("image", "nginx"), ("memory", "512M")])];
        let a = [actual(
            "web",
            &[("image", "nginx"), ("memory", "256M")],
            Some("s"),
        )];
        // Without the annotation, the hot `memory` difference is an Update.
        assert_eq!(plan(&d, &a, "s")[0].action, Action::Update);
        // Ignoring `memory`, the only difference is gone: NoOp.
        let p = plan_with_facts(&d, &a, "s", &BTreeMap::new(), &ignoring("web", &["memory"]));
        assert_eq!(p[0].action, Action::NoOp);
        assert!(p[0].diffs.is_empty());
    }

    /// A cold field normally forces a (refused) Replace; ignored, it drops out of
    /// the diff entirely, so it never escalates the action.
    #[test]
    fn an_ignored_cold_field_does_not_force_a_replace() {
        let d = [desired("web", &[("image", "nginx2")])];
        let a = [actual("web", &[("image", "nginx1")], Some("s"))];
        assert_eq!(plan(&d, &a, "s")[0].action, Action::Replace);
        let p = plan_with_facts(&d, &a, "s", &BTreeMap::new(), &ignoring("web", &["image"]));
        assert_eq!(p[0].action, Action::NoOp);
        assert!(p[0].cold_fields.is_empty());
    }

    /// The zero-behaviour-change invariant of phase 2: an empty ignore map yields
    /// exactly the plan the engine produced before the annotation existed.
    #[test]
    fn an_empty_ignore_map_is_the_pre_annotation_behaviour() {
        let d = [desired("web", &[("image", "nginx"), ("memory", "512M")])];
        let a = [actual(
            "web",
            &[("image", "nginx"), ("memory", "256M")],
            Some("s"),
        )];
        let base = plan(&d, &a, "s");
        let same = plan_with_facts(&d, &a, "s", &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(base[0].action, same[0].action);
        assert_eq!(base[0].diffs, same[0].diffs);
    }

    /// ADR-0088 A5: a protected resource that left the manifest is NOT pruned —
    /// it becomes a `NoOp` naming the protection, where an unprotected one is a
    /// `Delete`. The unprotected path is unchanged.
    #[test]
    fn a_protected_resource_is_kept_not_pruned() {
        let kept = Actual {
            protect: true,
            ..actual("keepme", &[("image", "nginx")], Some("s"))
        };
        let p = plan(&[], &[kept], "s");
        assert_eq!(p[0].action, Action::NoOp);
        assert!(p[0].reason.as_deref().unwrap().contains("protect"));
        let unprotected = actual("keepme", &[("image", "nginx")], Some("s"));
        assert_eq!(plan(&[], &[unprotected], "s")[0].action, Action::Delete);
    }

    /// ADR-0123 D4: a record kept by `reclaimPolicy: Retain` is a `NoOp` that
    /// says THAT, not «protected» — the author never wrote a protection.
    #[test]
    fn a_retained_volume_is_kept_and_says_why() {
        let kept = Actual {
            kind: "Volume".into(),
            protect: true,
            ..actual("data", &[("reclaimPolicy", "Retain")], Some("s"))
        };
        let p = plan(&[], &[kept], "s");
        assert_eq!(p[0].action, Action::NoOp);
        assert!(
            p[0].reason
                .as_deref()
                .unwrap()
                .starts_with("reclaimPolicy: Retain"),
            "{:?}",
            p[0].reason
        );
    }

    /// ADR-0088 A1: `update_class` is the ONE static classifier the diff reads,
    /// and it reproduces exactly the hand-written `hot_fields`/`grow_only_fields`
    /// for every Kind — the parity that lets the class become the source of truth
    /// with no plan changing. It also proves the two sets are DISJOINT (no field
    /// is both Live and GrowOnly), the well-formedness the A1 gate rests on.
    #[test]
    fn update_class_matches_the_hand_tables_for_every_kind() {
        for kind in k::stack_kinds() {
            let hot: BTreeSet<_> = hot_fields(kind).iter().collect();
            let grow: BTreeSet<_> = grow_only_fields(kind).iter().collect();
            assert!(
                hot.is_disjoint(&grow),
                "{kind}: a field cannot be both Live and GrowOnly"
            );
            for f in hot_fields(kind) {
                assert_eq!(update_class(kind, f), UpdateClass::Live, "{kind}/{f}");
            }
            for f in grow_only_fields(kind) {
                assert_eq!(update_class(kind, f), UpdateClass::GrowOnly, "{kind}/{f}");
            }
            // A field named in neither table is Replace, the safe default.
            assert_eq!(update_class(kind, "__absent__"), UpdateClass::Replace);
        }
    }

    /// Every field the NODE RECORD compares is classified, and classified `Live`.
    ///
    /// The gap this closes is ONE DIRECTION of the three-lists-must-agree rule.
    /// `stack::hot_fields_are_a_subset_of_the_compared` already refuses a live field that
    /// nobody compares. Nothing refused the reverse — a COMPARED field that is not live —
    /// and that is the direction that makes a Kind create-only: every field of a Kind
    /// absent from both tables is `Replace` by the safe default, so `stack apply` plans a
    /// destroy-and-recreate for any change and refuses it without `--replace`.
    /// `update_class_matches_the_hand_tables_for_every_kind` above cannot see it either:
    /// it compares the two hand tables against each other, and a Kind in neither is
    /// consistent with both.
    ///
    /// `kind: Node` was in exactly that state — `converges: true`, zero live fields, and
    /// `stack apply` refusing a declarative cordon as a destroy-and-recreate of the
    /// machine the operator is standing on.
    ///
    /// So this asserts against the Kind's REAL field set — `NodeRecord::version_fields`,
    /// the map the planner diffs — and not against a list copied by hand, which would
    /// drift the moment the record grows a sixth dimension.
    ///
    /// Only `Node` is covered here: the other Kinds' field sets are produced by their
    /// `desired()`, which reads the machine, and there is no pure way to enumerate them
    /// from this crate. The same hole may be open for another converging Kind, and
    /// finding out needs its own measurement — see ADR-0117's follow-up.
    #[test]
    fn every_field_of_the_node_record_converges_live() {
        use delonix_model::node_meta::{NodeRecord, Overcommit, Taint};

        // Every dimension populated, so `version_fields` emits all of them: the map
        // skips a field at its default, and a default-built record would assert nothing.
        let mut r = NodeRecord::default();
        r.spec.schedulable = false;
        r.spec.unschedulable_reason = "maintenance".into();
        r.spec.taints = vec![Taint {
            key: "dedicated".into(),
            value: "db".into(),
            effect: "NoSchedule".into(),
        }];
        r.spec.overcommit = Some(Overcommit {
            cpu: 2.0,
            memory: 1.5,
        });
        r.metadata
            .labels
            .insert("topology.delonix.io/region".into(), "eu-lis".into());

        let fields: Vec<String> = r.version_fields().into_keys().collect();
        assert_eq!(
            fields.len(),
            5,
            "the node record grew or lost a compared dimension: {fields:?} — classify \
             the new one in `hot_fields` before this test is relaxed"
        );
        for f in &fields {
            assert_eq!(
                update_class(k::NODE, f),
                UpdateClass::Live,
                "Node/{f} is not live, so changing it plans a destroy-and-recreate of the \
                 machine and `stack apply` refuses it without `--replace`"
            );
        }
    }

    /// A grow-only field converges live when it grows and plans a replace
    /// when it shrinks, and nothing else of the Kind changes behaviour.
    #[test]
    fn a_grow_only_field_is_hot_growing_and_cold_shrinking() {
        let sc = k::SYSTEM_CONTAINER;
        assert!(is_hot_change(sc, "rootfs", Some("1"), Some("2")));
        assert!(is_hot_change(sc, "rootfs", Some("2"), Some("2")));
        assert!(!is_hot_change(sc, "rootfs", Some("2"), Some("1")));
        assert!(!is_hot_change(sc, "rootfs", None, Some("2")));
        assert!(is_hot_change(sc, "memory", Some("512"), Some("256")));
        assert!(!is_hot_change(sc, "image", Some("a"), Some("b")));
        assert!(!is_hot_change(k::VM, "rootfs", Some("1"), Some("2")));
    }

    #[test]
    fn a_missing_resource_is_created() {
        let p = plan(&[desired("web", &[("image", "nginx")])], &[], "s");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].action, Action::Create);
        assert!(p[0].changed);
    }

    #[test]
    fn an_identical_resource_is_a_noop() {
        let p = plan(
            &[desired("web", &[("image", "nginx")])],
            &[actual("web", &[("image", "nginx")], Some("s"))],
            "s",
        );
        assert_eq!(p[0].action, Action::NoOp);
        assert!(!p[0].changed);
        assert!(p[0].diffs.is_empty());
    }

    /// The whole point of the module: a manifest that changed must produce
    /// work. Before this, `apply` printed «already exists, nothing to do».
    #[test]
    fn a_hot_field_produces_update_not_replace() {
        let p = plan(
            &[desired("web", &[("image", "nginx"), ("memory", "512M")])],
            &[actual(
                "web",
                &[("image", "nginx"), ("memory", "256M")],
                Some("s"),
            )],
            "s",
        );
        assert_eq!(p[0].action, Action::Update);
        assert_eq!(p[0].diffs.len(), 1);
        assert_eq!(p[0].diffs[0].field, "memory");
        assert_eq!(p[0].diffs[0].from.as_deref(), Some("256M"));
        assert_eq!(p[0].diffs[0].to.as_deref(), Some("512M"));
        assert!(p[0].diffs[0].hot);
    }

    #[test]
    fn a_cold_field_produces_replace_and_names_all_fields() {
        let p = plan(
            &[desired(
                "web",
                &[("image", "nginx:1.27"), ("user", "app"), ("memory", "512M")],
            )],
            &[actual(
                "web",
                &[
                    ("image", "nginx:1.24"),
                    ("user", "root"),
                    ("memory", "256M"),
                ],
                Some("s"),
            )],
            "s",
        );
        assert_eq!(p[0].action, Action::Replace);
        let reason = p[0].reason.as_deref().unwrap();
        assert!(reason.contains("image"), "{reason}");
        assert!(reason.contains("user"), "{reason}");
        // The hot field is still listed in the diff — the user must see
        // everything that changes, not only what forced the replace.
        assert!(p[0].diffs.iter().any(|d| d.field == "memory"));
    }

    /// Three-way, the row that a two-way diff cannot get right: a field the
    /// user set BY HAND (never ours) must survive an apply untouched.
    #[test]
    fn a_field_that_was_never_ours_is_not_reverted() {
        let a = Actual {
            last_applied: Some(map(&[("image", "nginx")])),
            ..actual(
                "web",
                &[("image", "nginx"), ("ports", "9999:80")],
                Some("s"),
            )
        };
        let p = plan(&[desired("web", &[("image", "nginx")])], &[a], "s");
        assert_eq!(
            p[0].action,
            Action::NoOp,
            "a hand-set field is not ours to revert: {:?}",
            p[0].diffs
        );
    }

    /// The other row: a field WE set, now gone from the manifest, is reverted.
    #[test]
    fn a_field_removed_from_the_manifest_is_reverted() {
        let a = Actual {
            last_applied: Some(map(&[("image", "nginx"), ("ports", "8080:80")])),
            ..actual(
                "web",
                &[("image", "nginx"), ("ports", "8080:80")],
                Some("s"),
            )
        };
        let p = plan(&[desired("web", &[("image", "nginx")])], &[a], "s");
        assert_eq!(p[0].action, Action::Update);
        assert_eq!(p[0].diffs[0].field, "ports");
        assert_eq!(p[0].diffs[0].to, None, "reverting means removing");
    }

    #[test]
    fn an_unowned_resource_is_adopted_not_duplicated() {
        let p = plan(
            &[desired("web", &[("image", "nginx")])],
            &[actual("web", &[("image", "nginx")], None)],
            "s",
        );
        assert_eq!(p[0].action, Action::Adopt);
        assert!(p[0].changed, "adopting stamps ownership, so it IS a change");
    }

    /// Two stacks converging the same resource would flap it on every apply.
    ///
    /// The holder's name is in `owner` and NOT in the reason (ADR-0022): the
    /// probe name is deliberately one that cannot appear by accident, because
    /// the sentence itself ends in «another stack» and a shorter name like
    /// `other` is a substring of it — the assertion would pass on a reason that
    /// still leaked.
    #[test]
    fn a_resource_of_another_stack_is_a_conflict_and_never_touched() {
        let p = plan(
            &[desired("web", &[("image", "nginx:1.27")])],
            &[actual(
                "web",
                &[("image", "nginx:1.24")],
                Some("pilha-alheia"),
            )],
            "s",
        );
        assert_eq!(p[0].action, Action::Conflict);
        let reason = p[0].reason.as_deref().unwrap();
        assert!(
            !reason.contains("pilha-alheia"),
            "the refusal names the other tenant's stack: {reason}"
        );
        assert_eq!(p[0].owner.as_deref(), Some("pilha-alheia"));
        assert!(
            p[0].diffs.is_empty(),
            "a conflict must not even compute a diff — there is nothing to offer"
        );
    }

    #[test]
    fn only_what_the_stack_owns_is_a_removal_candidate() {
        let p = plan(
            &[],
            &[
                actual("mine", &[("image", "nginx")], Some("s")),
                actual("others", &[("image", "nginx")], Some("other")),
                actual("by-hand", &[("image", "nginx")], None),
            ],
            "s",
        );
        assert_eq!(p.len(), 1, "only ours is a deletion candidate: {p:?}");
        assert_eq!(p[0].name, "mine");
        assert_eq!(p[0].action, Action::Delete);
    }

    /// A Kind outside the converging scope must be DECLARED, never omitted — a
    /// plan that hides a resource reads as «no changes», which is the exact
    /// dishonesty this module exists to remove.
    #[test]
    fn a_non_converging_kind_appears_in_the_plan() {
        let d = Desired {
            kind: "Vm".into(),
            name: "db".into(),
            fields: map(&[("memory", "4G")]),
            converges: false,
            ownable: true,
        };
        let a = Actual {
            kind: "Vm".into(),
            name: "db".into(),
            fields: map(&[("memory", "2G")]),
            owner: Some("s".into()),
            last_applied: None,
            protect: false,
        };
        let p = plan(&[d], &[a], "s");
        assert_eq!(p[0].action, Action::NotConverged);
        assert!(!p[0].changed);
    }

    #[test]
    fn last_applied_round_trips_and_a_corrupt_value_degrades_to_none() {
        let m = map(&[("image", "nginx"), ("cmd", "sh -c \"echo\nhi\"")]);
        let raw = encode_last_applied(&m);
        assert!(
            !raw.contains('\n'),
            "must survive a line-based record: {raw}"
        );
        assert_eq!(decode_last_applied(&raw).unwrap(), m);
        assert!(decode_last_applied("not json").is_none());
    }

    #[test]
    fn list_delta_gives_what_to_add_and_what_to_remove() {
        let (rm, add) = list_delta(Some("8080:80,9090:90"), Some("8080:80,7070:70"));
        assert_eq!(rm, vec!["9090:90".to_string()]);
        assert_eq!(add, vec!["7070:70".to_string()]);
        // A field that did not exist, and one that stopped existing.
        assert_eq!(list_delta(None, Some("a")), (vec![], vec!["a".to_string()]));
        assert_eq!(list_delta(Some("a"), None), (vec!["a".to_string()], vec![]));
        // Equal sets in a different order are not a delta — the same reason the
        // field values are sorted when they are built.
        assert_eq!(list_delta(Some("a,b"), Some("a,b")), (vec![], vec![]));
    }

    #[test]
    fn the_summary_counts_per_action() {
        let p = plan(
            &[
                desired("a", &[("image", "x")]),
                desired("b", &[("image", "y")]),
            ],
            &[actual("b", &[("image", "y")], Some("s"))],
            "s",
        );
        let s = summary(&p);
        assert_eq!(s.get("create"), Some(&1));
        assert_eq!(s.get("unchanged"), Some(&1));
    }

    /// SHARED content is neither adopted nor pruned. The same image serves every
    /// stack on the host; stamping it for one and removing it when that one
    /// stopped declaring it would pull it out from under the others.
    #[test]
    fn an_unownable_resource_is_never_adopted_nor_removed() {
        let d = Desired {
            kind: "Image".into(),
            name: "base".into(),
            fields: map(&[("ref", "alpine:latest")]),
            converges: true,
            ownable: false,
        };
        let a = Actual {
            kind: "Image".into(),
            name: "base".into(),
            fields: map(&[("ref", "alpine:latest")]),
            owner: None,
            last_applied: None,
            protect: false,
        };
        let p = plan(&[d], std::slice::from_ref(&a), "s");
        assert_eq!(
            p[0].action,
            Action::NoOp,
            "unowned is the NORMAL state of shared content, not something to fix"
        );
        // And outside the manifest it is still not a removal candidate.
        assert!(
            plan(&[], &[a], "s").is_empty(),
            "shared content never enters --prune"
        );
    }

    /// Without facts about the machine, a VM change is still a `Replace`: the
    /// reboot and hotplug classes depend on the backend and on whether the VM
    /// runs, and a plan that cannot see them must not guess the cheaper one.
    #[test]
    fn without_facts_a_vm_change_is_still_a_recreate() {
        assert!(
            hot_fields("Vm").is_empty(),
            "a hot field on a VM would promise an update the engine cannot perform"
        );
        let d = Desired {
            kind: "Vm".into(),
            name: "db".into(),
            fields: map(&[("memory", "4G")]),
            converges: true,
            ownable: true,
        };
        let a = Actual {
            kind: "Vm".into(),
            name: "db".into(),
            fields: map(&[("memory", "2G")]),
            owner: Some("s".into()),
            last_applied: None,
            protect: false,
        };
        let p = plan(&[d], &[a], "s");
        assert_eq!(p[0].action, Action::Replace);
        assert_eq!(p[0].cold_fields, vec!["memory".to_string()]);
    }

    /// `policy.json` is a node-wide singleton with no teardown: a cold field
    /// would plan a `Replace` that `--replace` cannot carry out. Turning the
    /// private-egress guard on in an applied manifest must converge in place.
    #[test]
    fn a_runtime_policy_change_converges_in_place() {
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        for field in [
            "denyPrivateEgress",
            "allowSourceCheckOptOut",
            "allowedSourcePrefixes",
            "allowedEgressPrefixes",
            "workloadSecurity",
        ] {
            let d = Desired {
                kind: k::RUNTIME_POLICY.into(),
                name: "node".into(),
                fields: map(&[(field, "true")]),
                converges: true,
                ownable: false,
            };
            let a = Actual {
                kind: k::RUNTIME_POLICY.into(),
                name: "node".into(),
                fields: map(&[(field, "false")]),
                owner: None,
                last_applied: None,
                protect: false,
            };
            let p = plan(&[d], &[a], "s");
            assert_eq!(
                p[0].action,
                Action::Update,
                "{field}: {:?}",
                p[0].cold_fields
            );
        }
    }

    /// A VM's hot fields are bookkeeping on its record — `labels`, the
    /// declared login reference (ADR-0048 D4) and the published ports, which
    /// take effect at the next boot (ADR-0130 D1) — and nothing that defines
    /// the machine: everything else stays a refused `Replace`.
    #[test]
    fn only_bookkeeping_changes_a_vm_without_recreating_it() {
        assert_eq!(hot_fields(k::VM), ["labels", "credentials", "ports"]);
        assert!(hot_fields(k::NETWORK).contains(&"labels"));
        assert!(hot_fields(k::VOLUME).contains(&"labels"));
    }

    /// A document's own labels are one plan field, the same string from the
    /// manifest and from the record; the engine's ownership labels never are.
    #[test]
    fn the_labels_field_is_canonical_and_leaves_the_engines_labels_out() {
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let declared = map(&[("tier", "front"), ("app", "web")]);
        let on_record = map(&[
            ("app", "web"),
            ("delonix.io/managed-by", "delonix"),
            ("delonix.io/stack", "shop"),
            ("tier", "front"),
        ]);
        assert_eq!(
            user_labels_field(&declared).as_deref(),
            Some(r#"{"app":"web","tier":"front"}"#)
        );
        assert_eq!(user_labels_field(&declared), user_labels_field(&on_record));
        // Nothing declared says nothing: no field, so labels put on by hand
        // are not this document's to revert.
        assert_eq!(user_labels_field(&map(&[])), None);
        assert_eq!(
            user_labels_field(&map(&[("delonix.io/stack", "shop")])),
            None
        );
    }

    /// Moving the field sets what is declared and removes what no longer is —
    /// and never touches a key the engine owns, whatever a manifest says.
    #[test]
    fn a_labels_change_sets_removes_and_never_touches_reserved_keys() {
        let from = r#"{"app":"web","tier":"front"}"#;
        let to = r#"{"app":"api","delonix.io/stack":"mine"}"#;
        let mut delta = labels_delta(Some(from), Some(to));
        delta.sort();
        assert_eq!(
            delta,
            vec![
                ("app".to_string(), Some("api".to_string())),
                ("tier".to_string(), None),
            ]
        );
        assert_eq!(
            labels_delta(Some(from), None),
            vec![("app".to_string(), None), ("tier".to_string(), None)]
        );
        assert!(labels_delta(None, None).is_empty());
    }

    // ---- the reboot class (ADR-0012) and live growth (ADR-0068 D9) ---------

    fn mib(s: &str) -> Option<u64> {
        let t = s.trim();
        if let Some(n) = t.strip_suffix('G') {
            return n.parse::<u64>().ok().map(|v| v * 1024);
        }
        t.strip_suffix('M').unwrap_or(t).parse().ok()
    }

    fn count(s: &str) -> Option<u64> {
        s.parse().ok()
    }

    fn vm_plan(
        desired_fields: &[(&str, &str)],
        actual_fields: &[(&str, &str)],
        facts: Facts,
    ) -> Change {
        let d = Desired {
            kind: k::VM.into(),
            name: "db".into(),
            fields: map(desired_fields),
            converges: true,
            ownable: true,
        };
        let a = Actual {
            kind: k::VM.into(),
            name: "db".into(),
            fields: map(actual_fields),
            owner: Some("s".into()),
            last_applied: None,
            protect: false,
        };
        let mut all = BTreeMap::new();
        all.insert((k::VM.to_string(), "db".to_string()), facts);
        plan_with_facts(&[d], &[a], "s", &all, &BTreeMap::new()).remove(0)
    }

    fn vm_facts(running: Option<bool>) -> Facts {
        let mut f = Facts {
            running,
            ..Facts::default()
        };
        for x in ["vcpus", "memory", "network"] {
            f.reboot.insert(x.into());
        }
        f.numeric.insert("memory".into(), mib);
        f.numeric.insert("vcpus".into(), count);
        f
    }

    /// The point of ADR-0012: a field that is neither hot nor hot-pluggable
    /// plans a REBOOT on a running VM, never a `Replace` that throws the disk
    /// away — and the change names every field that needs it.
    #[test]
    fn a_reboot_field_on_a_running_vm_plans_a_reboot_not_a_replace() {
        let c = vm_plan(
            &[("vcpus", "4"), ("memory", "4G"), ("disk", "/i.qcow2")],
            &[("vcpus", "2"), ("memory", "2G"), ("disk", "/i.qcow2")],
            vm_facts(Some(true)),
        );
        assert_eq!(c.action, Action::Reboot);
        assert!(c.changed);
        assert!(c.cold_fields.is_empty(), "{:?}", c.cold_fields);
        assert_eq!(c.reboot_fields, vec!["memory".to_string(), "vcpus".into()]);
        assert!(c.diffs.iter().all(|d| d.reboot && !d.hot), "{:?}", c.diffs);
        assert!(c.reason.as_deref().unwrap().contains("stop and a start"));
    }

    /// **BUG FIXED: every edit of a `kind: Gateway` demanded `--replace`.**
    ///
    /// `hot_fields` had no `GATEWAY` arm, so all four compared fields fell to
    /// `_ => &[]` and classified Cold. Reported live while switching a
    /// cloudflare tunnel's provider:
    ///
    /// ```text
    /// ✗ Gateway/kambacode-lr-tunnel: does not converge live: provider —
    ///   pass `--replace Gateway/kambacode-lr-tunnel` …
    /// error[DX-1000] stack apply refused: 1 resource(s) need an explicit decision
    /// ```
    ///
    /// A tunnel is an agent process plus a record: `tunnel::apply_one` signals
    /// the old agent, spawns the new one and rewrites the record under the
    /// same name, which is precisely a live convergence — and
    /// `stack::converge_and_stamp` had the `k::GATEWAY` arm calling it all
    /// along, unreachable because the planner could never emit `Update`.
    /// Removing the `k::GATEWAY` arm from `hot_fields` makes this fail.
    #[test]
    fn every_compared_field_of_a_gateway_converges_live() {
        let gw = |fields: &[(&str, &str)]| (map(fields), "t".to_string());
        for (field, from, to) in [
            ("provider", "cloudflare", "ngrok"),
            ("localPort", "8443", "8080"),
            ("hostname", "a.example.org", "b.example.org"),
            ("insecureSkipTlsVerify", "true", "false"),
        ] {
            let (want, name) = gw(&[(field, to)]);
            let (have, _) = gw(&[(field, from)]);
            let c = plan(
                &[Desired {
                    kind: k::GATEWAY.into(),
                    name: name.clone(),
                    fields: want,
                    converges: true,
                    ownable: false,
                }],
                &[Actual {
                    kind: k::GATEWAY.into(),
                    name,
                    fields: have,
                    owner: Some("s".into()),
                    last_applied: None,
                    protect: false,
                }],
                "s",
            )
            .remove(0);
            assert_eq!(
                c.action,
                Action::Update,
                "{field}: should converge live, not require --replace"
            );
            assert!(c.cold_fields.is_empty(), "{field}: {:?}", c.cold_fields);
            assert!(c.diffs.iter().all(|d| d.hot), "{field}: {:?}", c.diffs);
        }
    }

    /// Unknown (or paused) is planned as running: the gate is asked for.
    #[test]
    fn an_unknown_power_state_plans_the_reboot_too() {
        let c = vm_plan(&[("vcpus", "4")], &[("vcpus", "2")], vm_facts(None));
        assert_eq!(c.action, Action::Reboot);
    }

    /// On a STOPPED VM the same change costs nothing: it is an `Update`, and
    /// the diff still says which class it is, for the executor.
    #[test]
    fn a_reboot_field_on_a_stopped_vm_is_a_plain_update() {
        let c = vm_plan(&[("vcpus", "4")], &[("vcpus", "2")], vm_facts(Some(false)));
        assert_eq!(c.action, Action::Update);
        assert!(c.reboot_fields.is_empty());
        assert!(c.diffs[0].reboot);
    }

    /// The disk image is identity: it stays a `Replace`, and only it is named
    /// cold — the reboot field that came with it is not.
    #[test]
    fn a_disk_change_still_recreates_and_names_only_the_cold_field() {
        let c = vm_plan(
            &[("vcpus", "4"), ("disk", "/b.qcow2")],
            &[("vcpus", "2"), ("disk", "/a.qcow2")],
            vm_facts(Some(true)),
        );
        assert_eq!(c.action, Action::Replace);
        assert_eq!(c.cold_fields, vec!["disk".to_string()]);
    }

    /// Growth inside the hotplug ceiling on a running VM is live; beyond the
    /// ceiling, or a decrease, is a reboot.
    #[test]
    fn growth_inside_the_ceiling_is_live_and_everything_else_reboots() {
        let mut f = vm_facts(Some(true));
        f.live_growth.insert(
            "vcpus".into(),
            LiveGrowth {
                ceiling: 4,
                parse: count,
            },
        );
        f.live_growth.insert(
            "memory".into(),
            LiveGrowth {
                ceiling: 4096,
                parse: mib,
            },
        );
        let c = vm_plan(
            &[("vcpus", "4"), ("memory", "4G")],
            &[("vcpus", "2"), ("memory", "2048M")],
            f.clone(),
        );
        assert_eq!(c.action, Action::Update, "{c:?}");
        assert!(c.diffs.iter().all(|d| d.hot && !d.reboot), "{:?}", c.diffs);
        let over = vm_plan(&[("vcpus", "5")], &[("vcpus", "2")], f.clone());
        assert_eq!(over.action, Action::Reboot);
        let down = vm_plan(&[("vcpus", "1")], &[("vcpus", "2")], f.clone());
        assert_eq!(down.action, Action::Reboot);
        // Not running: no live growth, and a reboot of a stopped VM is free.
        let mut stopped = f;
        stopped.running = Some(false);
        let c = vm_plan(&[("vcpus", "3")], &[("vcpus", "2")], stopped);
        assert_eq!(c.action, Action::Update);
        assert!(c.diffs[0].reboot);
    }

    /// `2G` and `2048M` are the same memory: no difference, ever.
    #[test]
    fn a_numeric_field_is_compared_by_value() {
        let c = vm_plan(
            &[("memory", "2G")],
            &[("memory", "2048M")],
            vm_facts(Some(true)),
        );
        assert_eq!(c.action, Action::NoOp, "{c:?}");
        assert!(c.diffs.is_empty());
    }

    /// The new action is a change for `--detailed-exitcode`, has its own
    /// marker and its own summary key, and the reboot flag is absent from the
    /// JSON of a diff that does not reboot (an older reader sees what it saw).
    #[test]
    fn the_reboot_action_is_a_change_with_its_own_marker_and_key() {
        assert!(Action::Reboot.is_change());
        assert_eq!(Action::Reboot.marker(), "~↻");
        let c = vm_plan(&[("vcpus", "4")], &[("vcpus", "2")], vm_facts(Some(true)));
        assert_eq!(summary(std::slice::from_ref(&c)).get("reboot"), Some(&1));
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains(r#""action":"reboot""#), "{json}");
        assert!(json.contains(r#""reboot_fields":["vcpus"]"#), "{json}");
        let plain = vm_plan(&[("labels", "x")], &[("labels", "y")], vm_facts(Some(true)));
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("reboot"), "{json}");
    }
}
