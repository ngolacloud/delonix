//! `delonix volume` — named volumes (create/ls/rm/inspect).

use super::kinds as k;
use std::path::PathBuf;

use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;
use delonix_model::{Error, Result};
use delonix_storage::pool::VolumeId;
use delonix_volume::{parse_size_bytes, VolumeStore};
use serde::{Deserialize, Serialize};

use super::manifest::{self, ManifestDoc};
use super::output;
use super::util::state_root;

/// `spec` of `kind: Volume` — mirrors the fields of `VolumeCmd::Create`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct VolumeSpec {
    #[serde(default = "default_driver")]
    driver: String,
    device: Option<String>,
    /// Canonical `mountOptions` (uniform with `kind: Storage`); `options`
    /// is still accepted (backward-compat).
    #[serde(rename = "mountOptions", alias = "options")]
    options: Option<String>,
    quota: Option<String>,
    /// Usage percentage above which `ls`/`describe` flag a WARN (default 90).
    ///
    /// The record has carried this since volumes had quotas; the manifest could
    /// not set it, so a declarative volume was stuck with the default while the
    /// CLI could change it. It arrived with the `share:` block below, which
    /// needs it, and applies to every volume for the same reason it always did.
    #[serde(default, rename = "alertPct")]
    alert_pct: Option<u8>,
    /// A subdirectory carved out of ANOTHER volume, with its own name, quota and
    /// consumers — what `kind: ShareVolume` used to be a Kind of its own for.
    ///
    /// It is a block and not a Kind because a share IS a volume: it was already
    /// registered as one (`VolumeStore::register_external`), and the separate
    /// Kind only added a second record whose one unique field was the parent's
    /// name. The block sits beside `nfs:`/`cifs:`/`webdav:` and is exclusive
    /// with them for the reason `net_share` gives: a volume is one mount, and a
    /// share does not mount anything — it points inside a mount someone else made.
    #[serde(default)]
    share: Option<ShareBlock>,
    /// NFS export. One of the three network-share blocks — the block's NAME is
    /// the type, so a type cannot contradict its own declaration (the same shape
    /// `kind: Workload` uses for `spec.container`/`spec.vm`).
    #[serde(default)]
    nfs: Option<super::storage::NetShareSpec>,
    /// SMB/CIFS share (Samba, Windows, TrueNAS SMB).
    #[serde(default)]
    cifs: Option<super::storage::NetShareSpec>,
    /// WebDAV (Nextcloud, ownCloud).
    #[serde(default)]
    webdav: Option<super::storage::NetShareSpec>,
    /// OPTIONAL: create what the share block consumes, instead of requiring it
    /// to exist already (ADR-0009). Absent, this Kind behaves exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provision: Option<super::provision::ProvisionSpec>,
    /// The storage pool this volume is allocated in (ADR-0067) — the NAME of a
    /// `kind: StoragePool`. Needs `size`; exclusive with every other backing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pool: Option<String>,
    /// The size asked of the pool (`10G`). Only with `pool`: a volume outside
    /// a pool has a `quota`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<String>,
    /// How the volume may be mounted, with Kubernetes' names (ADR-0123 D4):
    /// `ReadWriteOnce`, `ReadOnlyMany`, `ReadWriteMany` or `ReadWriteOncePod`.
    /// Absent, `ReadWriteMany` for `nfs:`/`cifs:`/`share:` and `ReadWriteOnce`
    /// otherwise. On one node `ReadWriteOnce` and `ReadWriteMany` mount alike;
    /// `ReadOnlyMany` refuses a mount without `readOnly: true`, and
    /// `ReadWriteOncePod` refuses a second Pod mounting it.
    ///
    /// Published as an `enum` on the ITEM, so an editor refuses
    /// `ReadWriteOncePid` where `check_modes_and_reclaim` already does; kept in
    /// step with `ACCESS_MODES` by
    /// `the_published_schema_offers_the_same_volume_sets_as_the_code`.
    #[serde(default, rename = "accessModes", skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("items" = {
        "type": "string",
        "enum": ["ReadWriteOnce", "ReadOnlyMany", "ReadWriteMany", "ReadWriteOncePod"]
    }))]
    access_modes: Vec<String>,
    /// What happens to the data when the volume leaves the manifest: `Retain`
    /// (the default) keeps it — `--prune` and `stack destroy` leave the volume
    /// and say so, and `delonix volume rm` removes it —; `Delete` lets them
    /// remove it with its data.
    ///
    /// Published as an `enum`, with `null` for the absent case the engine reads
    /// as `Retain`; kept in step with `RECLAIM_POLICIES` by
    /// `the_published_schema_offers_the_same_volume_sets_as_the_code`.
    #[serde(
        default,
        rename = "reclaimPolicy",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(extend("enum" = ["Retain", "Delete", null]))]
    reclaim_policy: Option<String>,
}

/// The `accessModes` Kubernetes accepts.
pub(crate) const ACCESS_MODES: &[&str] = &[
    "ReadWriteOnce",
    "ReadOnlyMany",
    "ReadWriteMany",
    "ReadWriteOncePod",
];
/// The `reclaimPolicy` values; the first is the default.
pub(crate) const RECLAIM_POLICIES: &[&str] = &["Retain", "Delete"];
/// The label a volume record carries its `reclaimPolicy` on. Absent reads as
/// `Retain`, so a volume applied before the field existed is kept too.
pub(crate) const RECLAIM_LABEL: &str = "delonix.io/reclaim-policy";

/// `spec.share` — the volume this one is carved out of.
///
/// One field, because the rest was already on the volume: `quota`/`alertPct` are
/// the spec's own, so a share sets them exactly where every other volume does
/// instead of in a second place that would have to be kept in agreement.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct ShareBlock {
    /// Name of the volume to carve this one out of — typically a network volume
    /// (`nfs:`/`cifs:`/`webdav:`), which is the case the feature exists for, but
    /// any volume works: the mechanism is a real subdirectory of its mountpoint.
    ///
    /// `storageRef` is the spelling `kind: ShareVolume` used, kept as an alias so
    /// a manifest that only renames its Kind does not also have to rename this.
    #[serde(alias = "storageRef")]
    pub from: String,
}

impl VolumeSpec {
    /// The `reclaimPolicy` as written, or `Retain`.
    pub(crate) fn reclaim_policy(&self) -> &str {
        self.reclaim_policy
            .as_deref()
            .unwrap_or(RECLAIM_POLICIES[0])
    }

    /// Refuses an `accessModes` or `reclaimPolicy` Kubernetes would refuse:
    /// an unknown value, or `ReadWriteOncePod` beside another mode.
    pub(crate) fn check_modes_and_reclaim(&self, name: &str) -> Result<()> {
        let bad = |why: String| {
            Err(Error::Invalid(super::po::tf(
                "Volume '{name}': {why}",
                &[("name", name), ("why", &why)],
            )))
        };
        if let Some(m) = self
            .access_modes
            .iter()
            .find(|m| !ACCESS_MODES.contains(&m.as_str()))
        {
            return bad(super::po::tf(
                "spec.accessModes: '{mode}' is not one of {modes}",
                &[("mode", m), ("modes", &ACCESS_MODES.join(", "))],
            ));
        }
        if self.access_modes.len() > 1 && self.access_modes.iter().any(|m| m == "ReadWriteOncePod")
        {
            return bad(super::po::t(
                "spec.accessModes: `ReadWriteOncePod` cannot be combined with another mode",
            )
            .to_string());
        }
        if let Some(p) = self.reclaim_policy.as_deref() {
            if !RECLAIM_POLICIES.contains(&p) {
                return bad(super::po::tf(
                    "spec.reclaimPolicy: '{policy}' is `Retain` or `Delete`",
                    &[("policy", p)],
                ));
            }
        }
        Ok(())
    }

    /// The parent this volume is a share of, if any.
    pub(crate) fn share_from(&self) -> Option<&str> {
        self.share.as_ref().map(|s| s.from.as_str())
    }

    /// Refuses a `share:` that also asks for something a share cannot have.
    ///
    /// A share does not mount anything — it is a subdirectory INSIDE a mount
    /// another volume already made — so a `nfs:` block, a `device`, a
    /// non-`local` driver or a `provision:` beside it are not a richer share:
    /// they are two different volumes described in one document. Accepting the
    /// pair and honouring one of them is the silent-drop this engine keeps
    /// removing; the refusal names the field it found.
    pub(crate) fn check_share_exclusivity(&self) -> Result<()> {
        if self.share.is_none() {
            return Ok(());
        }
        let mut clash: Vec<&str> = Vec::new();
        if self.net_share()?.is_some() {
            clash.push("nfs/cifs/webdav");
        }
        if self.provision.is_some() {
            clash.push("provision");
        }
        if self.device.is_some() {
            clash.push("device");
        }
        if self.driver != default_driver() {
            clash.push("driver");
        }
        if clash.is_empty() {
            return Ok(());
        }
        Err(Error::Invalid(super::po::tf(
            "a volume with a `share:` block cannot also declare {fields} — a share is a \
             subdirectory of the volume named in `share.from`, and mounts nothing of its own",
            &[("fields", &clash.join(", "))],
        )))
    }

    /// Refuses a `pool:` that comes with another backing, and a `size` without
    /// a pool. A volume in a pool is the pool's: an `nfs:` block, a `share:`,
    /// a `device`, another driver or a `provision:` beside it are two answers
    /// to where the data lives, and honouring one of them in silence is the
    /// defect this engine keeps removing. `quota` is refused too: in a pool
    /// the size IS the limit, and two numbers for it would disagree.
    pub(crate) fn check_pool_exclusivity(&self, name: &str) -> Result<()> {
        let refuse = |text: String| -> Result<()> {
            Err(delonix_storage::Error::InvalidPoolRequest(text).into())
        };
        if self.pool.is_none() {
            if self.size.is_some() {
                return refuse(super::po::tf(
                    "volume '{name}': `size` only applies to a volume in a storage pool \
                     (`pool:`) — outside a pool, use `quota`",
                    &[("name", name)],
                ));
            }
            return Ok(());
        }
        let mut clash: Vec<&str> = Vec::new();
        if self.share.is_some() {
            clash.push("share");
        }
        if self.nfs.is_some() || self.cifs.is_some() || self.webdav.is_some() {
            clash.push("nfs/cifs/webdav");
        }
        if self.provision.is_some() {
            clash.push("provision");
        }
        if self.device.is_some() {
            clash.push("device");
        }
        if self.options.is_some() {
            clash.push("mountOptions");
        }
        if self.driver != default_driver() {
            clash.push("driver");
        }
        if self.quota.is_some() {
            clash.push("quota");
        }
        if !clash.is_empty() {
            return refuse(super::po::tf(
                "volume '{name}': a volume in a storage pool cannot also declare {fields} — the \
                 pool is what backs it, and `size` is its limit",
                &[("name", name), ("fields", &clash.join(", "))],
            ));
        }
        if self.size.is_none() {
            return refuse(super::po::tf(
                "volume '{name}': a volume in a storage pool needs a `size` (e.g. 10G)",
                &[("name", name)],
            ));
        }
        Ok(())
    }

    /// The network-share block, if any — `(type, block)`.
    ///
    /// **Exactly one, or none.** Two blocks are two different mounts asked of
    /// one volume, and picking by precedence would mount one of them and drop
    /// the other in silence. Same fail-closed treatment `lower_workload` gives a
    /// type that brings more than its own block.
    pub(crate) fn net_share(
        &self,
    ) -> Result<Option<(&'static str, &super::storage::NetShareSpec)>> {
        let present: Vec<(&'static str, &super::storage::NetShareSpec)> = [
            ("nfs", self.nfs.as_ref()),
            ("cifs", self.cifs.as_ref()),
            ("webdav", self.webdav.as_ref()),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect();
        match present.len() {
            0 => Ok(None),
            1 => Ok(Some(present[0])),
            _ => Err(Error::Invalid(super::po::tf(
                "a volume declares more than one network share ({kinds}) — a volume is one mount",
                &[(
                    "kinds",
                    &present
                        .iter()
                        .map(|(k, _)| *k)
                        .collect::<Vec<_>>()
                        .join(", "),
                )],
            ))),
        }
    }
}

fn default_driver() -> String {
    "local".to_string()
}

/// Names accepted in the `kind: Volume` `spec` (canonical + aliases), for the
/// unknown-field warning.
pub(crate) const VOLUME_SPEC_FIELDS: &[&str] = &[
    "driver",
    "device",
    "mountOptions",
    "options",
    "quota",
    "alertPct",
    // A subdirectory of ANOTHER volume — `kind: ShareVolume` folded in here.
    "share",
    // Network-share blocks — `kind: Storage` folded in here.
    "nfs",
    "cifs",
    "webdav",
    // Optional provisioning of what the share block consumes.
    "provision",
    // A volume allocated in a storage pool (ADR-0067).
    "pool",
    "size",
    // How it mounts, and what a removal does to the data (ADR-0123 D4).
    "accessModes",
    "reclaimPolicy",
];

/// Accepted keys of `spec.share` (drift-guard): `from` and the alias
/// `storageRef` that `kind: ShareVolume` spelt it with.
pub(crate) const SHARE_BLOCK_FIELDS: &[&str] = &["from", "storageRef"];

/// Counts the unknown keys INSIDE a Volume's blocks — the network-share blocks,
/// `share:` and `provision:` — for the manifest load.
///
/// The top-level guard only sees the spec's own keys. These used to be checked
/// by the apply, after the load had already accepted the manifest: measured on
/// 2026-10-22, `nfs: { readOnlyy: true }` passed `validate` («OK») and `plan`,
/// and the apply warned and went on to mount the export read-WRITE;
/// `share: { fromm: … }` was not seen by anything. Called from the load, the
/// count refuses the manifest before any effect (ADR-0069 D1), on every path.
pub(crate) fn warn_unknown_nested(doc: &manifest::ManifestDoc) {
    for block in ["nfs", "cifs", "webdav"] {
        manifest::warn_unknown_fields_in(doc, block, super::storage::NET_SHARE_FIELDS);
    }
    manifest::warn_unknown_fields_in(doc, "share", SHARE_BLOCK_FIELDS);
    super::provision::warn_unknown(doc);
}

/// Fields the reconciler compares for a `kind: Volume`. `quota` is the only one
/// that converges hot (`VolumeStore::set_quota`); changing the driver or the
/// device of a volume that already holds data is a replace, and a replace of a
/// volume means the data goes — which is exactly why `apply` refuses it without
/// `--replace`.
pub(crate) const RECONCILED_VOLUME_FIELDS: &[&str] = &[
    "driver",
    "device",
    "mountOptions",
    "quota",
    "alertPct",
    "parent",
    "pool",
    "reclaimPolicy",
    "labels",
];

/// The manifest side, in comparable form.
///
/// A network-share block is translated through the SAME `share_mount` the apply
/// uses. Comparing the block's own fields instead would report a difference on
/// every plan for every network volume — the record stores the derived
/// driver/device/options, never the friendly declaration.
fn desired_volume_fields(
    name: &str,
    spec: &VolumeSpec,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut f = std::collections::BTreeMap::new();
    let (driver, device, options) = match spec.net_share()? {
        Some((kind, block)) => {
            let m = super::storage::share_mount(name, kind, block)?;
            (m.driver, Some(m.device), m.options)
        }
        None => (
            spec.driver.clone(),
            spec.device.clone(),
            spec.options.clone(),
        ),
    };
    f.insert("driver".into(), driver);
    if let Some(d) = device {
        f.insert("device".into(), d);
    }
    if let Some(o) = options {
        f.insert("mountOptions".into(), o);
    }
    // The manifest says `10G`, the record stores bytes. Normalize the manifest
    // side through the SAME parser the creation path uses, or a quota would
    // read as changed on every plan.
    if let Some(q) = &spec.quota {
        if let Some(bytes) = delonix_volume::parse_size_bytes(q) {
            f.insert("quota".into(), bytes.to_string());
        }
    }
    if let Some(a) = spec.alert_pct {
        f.insert("alertPct".into(), a.to_string());
    }
    // Comparing the PARENT is what makes re-pointing a share at another volume
    // show up as the destructive change it is: the share is a subdirectory of
    // that parent, so a different parent is a different directory and the bytes
    // already written stay in the old one. It is a cold field for exactly that
    // reason (`hot_fields`), which turns the diff into a refused `Replace`
    // instead of a silent move.
    if let Some(p) = spec.share_from() {
        f.insert("parent".into(), p.to_string());
    }
    // A volume in a pool: the pool is COLD (a volume never moves between
    // pools — the data is in the first one), and the size is compared as the
    // quota the record keeps it in, so growing it converges hot.
    if let Some(pool) = &spec.pool {
        f.insert("pool".into(), pool.clone());
        if let Some(bytes) = spec
            .size
            .as_deref()
            .and_then(delonix_volume::parse_size_bytes)
        {
            f.insert("quota".into(), bytes.to_string());
        }
    }
    // Bookkeeping on the record (a label), so it converges hot: changing it
    // changes what a later `--prune` does, never the data.
    f.insert("reclaimPolicy".into(), spec.reclaim_policy().to_string());
    Ok(f)
}

/// The machine side, in the same comparable form.
fn actual_volume_fields(v: &delonix_volume::Volume) -> std::collections::BTreeMap<String, String> {
    let mut f = std::collections::BTreeMap::new();
    f.insert("driver".into(), v.driver.clone());
    if let Some(d) = &v.device {
        f.insert("device".into(), d.clone());
    }
    if let Some(o) = &v.options {
        f.insert("mountOptions".into(), o.clone());
    }
    if let Some(q) = v.quota_bytes {
        f.insert("quota".into(), q.to_string());
    }
    if let Some(a) = v.alert_pct {
        f.insert("alertPct".into(), a.to_string());
    }
    if let Some(p) = &v.parent {
        f.insert("parent".into(), p.clone());
    }
    if let Some(p) = &v.pool {
        f.insert("pool".into(), p.clone());
    }
    f.insert(
        "reclaimPolicy".into(),
        v.labels
            .get(RECLAIM_LABEL)
            .cloned()
            .unwrap_or_else(|| RECLAIM_POLICIES[0].to_string()),
    );
    f
}

/// Destroys a volume so the normal creation path can rebuild it. **This
/// destroys the data**: everything written into the volume is gone, and no
/// manifest can rebuild it. Only `quota`, `alertPct` and `labels` converge
/// without recreating (`reconcile::hot_fields`), so EVERY other edit to a
/// `kind: Volume` arrives here.
///
/// It is reached only from an authorized `Replace`, and `--replace all` is
/// enough: `stack::blocked_changes` continues on `allow_all` for every Kind
/// but a Snapshot re-point (ADR-0120 D2). So the flag that authorizes the
/// deletion of these bytes need not name this volume, and the plan that
/// precedes it names the field, never the bytes. Measured 2026-12-06 on the
/// real binary: a one-word `mountOptions` edit plus `--replace all` emptied a
/// volume holding 58 bytes, with `rc=0`. Whether a blanket flag should
/// authorize destroying data that no manifest can rebuild is ADR-0120's
/// question, answered there for `kind: Snapshot` only
/// (`snapshot::repoint_reason`); for a volume, and for the volume a
/// `kind: SystemContainer` owns, it is still open.
///
/// Also the teardown of `stack destroy`, `apply --prune` and a GitOps pass
/// with `prune: true`. It does NOT force: the in-use check of `volume rm`
/// still runs. Those paths remove the stack's own containers first (teardown
/// order is the reverse of creation), so a container still mounting the
/// volume here belongs to someone else — another stack, or one run by hand —
/// and deleting the data under it with rc=0 was the 2026-12-02 production
/// review's H12. The refusal names who mounts it.
pub(crate) fn remove_for_replace(name: &str) -> Result<()> {
    let (store, name) = store_for_plan_name(name)?;
    cmd_rm(&store, &name, false)
}

/// Applies the hot part of a plan. `quota` is the only field that converges
/// without recreating the volume — and recreating a volume means the data goes,
/// which is why everything else is a `Replace` that `apply` refuses by default.
pub(crate) fn converge(name: &str, diffs: &[super::reconcile::FieldDiff]) -> Result<()> {
    let (store, name) = store_for_plan_name(name)?;
    let name = name.as_str();
    // ONE call for both fields, and that is not tidiness — `set_quota` treats its
    // two arguments differently on purpose: `quota: None` REMOVES the cap (a
    // manifest that drops the field means it), while `alert_pct: None` LEAVES the
    // threshold alone. So converging `alertPct` on its own with a `None` quota
    // would silently delete a quota nobody touched. What is not in the diff comes
    // from the record, not from a default.
    let current = store.inspect(name)?;
    let mut quota = current.quota_bytes;
    let mut alert = None;
    let mut quota_touched = false;
    for d in diffs {
        if d.field != "labels" && d.field != "reclaimPolicy" {
            quota_touched = true;
        }
        match d.field.as_str() {
            "labels" => {
                store.set_metadata(
                    name,
                    &super::reconcile::labels_delta(d.from.as_deref(), d.to.as_deref()),
                    &[],
                )?;
            }
            "reclaimPolicy" => {
                store.set_metadata(name, &[(RECLAIM_LABEL.to_string(), d.to.clone())], &[])?;
            }
            "quota" => quota = d.to.as_deref().and_then(|v| v.parse::<u64>().ok()),
            "alertPct" => alert = d.to.as_deref().and_then(|v| v.parse::<u8>().ok()),
            other => {
                return Err(Error::Invalid(format!(
                    "volume/{name}: '{other}' does not converge hot — bug in \
                     `reconcile::hot_fields`"
                )))
            }
        }
    }
    // A volume in a pool goes back through the pool: a new size is checked
    // against the administrator's cap and the pool's ceiling, exactly as the
    // first allocation was.
    if let Some(pool) = current.pool.as_deref() {
        let size = quota.ok_or_else(|| {
            Error::Invalid(format!(
                "volume/{name}: a volume in a storage pool keeps a size"
            ))
        })?;
        super::storage_pool::ensure_volume(
            &store,
            &VolumeId::new(None, name),
            pool,
            &size.to_string(),
            alert,
        )?;
        return Ok(());
    }
    // `privileged: false`, the same as `create_volume`'s own call: the hard
    // ext4-loopback cap belongs to the root model, and a declarative apply must
    // not quietly take a different route from the imperative one it mirrors.
    // A change of labels alone is bookkeeping on the record: it has no reason
    // to go through the quota path.
    if quota_touched {
        store.set_quota(name, quota, alert, false)?;
    }
    Ok(())
}

/// The name a namespace-scoped volume goes by IN A PLAN: `<namespace>/<name>`.
///
/// The reconciler identifies a resource by `(kind, name)`, and a share is scoped
/// by namespace — two tenants may each have a `db`, which is the isolation the
/// feature exists for. Unqualified, those two are one resource to the planner:
/// one of them is reported as drift from the other on every plan, and a
/// `--replace Volume/db` would destroy both. Qualifying is what keeps them
/// distinct, and it reads the way the rest of the output already does
/// (`sharevolume ls` has shown NAMESPACE and NAME side by side all along).
///
/// A plain volume is NOT scoped and keeps its bare name — its store is the
/// global one and it always was.
pub(crate) fn scoped_plan_name(namespace: &str, name: &str) -> String {
    format!("{namespace}/{name}")
}

/// The inverse: the store a plan name belongs to, and the name inside it.
///
/// The two are returned together because they are one decision — resolving the
/// store from the global one and then using the qualified name inside it is the
/// mistake this prevents (it would look for a volume literally called
/// `teamA/db`, and `valid_name` rejects the slash).
fn store_for_plan_name(name: &str) -> Result<(VolumeStore, String)> {
    match name.split_once('/') {
        Some((ns, bare)) => Ok((
            VolumeStore::open_scoped(state_root(), ns)?,
            bare.to_string(),
        )),
        None => Ok((VolumeStore::open(state_root())?, name.to_string())),
    }
}

/// Records that this stack owns the volume, and what it last applied.
pub(crate) fn stamp(
    name: &str,
    stack: &str,
    fields: &std::collections::BTreeMap<String, String>,
    protected: bool,
) -> Result<()> {
    let (store, name) = store_for_plan_name(name)?;
    // The document's own labels go on with the stamp: this is the one step
    // every applied volume passes through, created or adopted.
    let mut labels = super::reconcile::labels_delta(
        None,
        fields
            .get(super::reconcile::LABELS_FIELD)
            .map(String::as_str),
    );
    labels.extend([
        (
            super::reconcile::STACK_LABEL.to_string(),
            Some(stack.to_string()),
        ),
        (
            super::reconcile::MANAGED_BY.to_string(),
            Some("delonix".to_string()),
        ),
    ]);
    if protected {
        labels.push((
            super::reconcile::PROTECT.to_string(),
            Some("true".to_string()),
        ));
    }
    if let Some(p) = fields.get("reclaimPolicy") {
        labels.push((RECLAIM_LABEL.to_string(), Some(p.clone())));
    }
    let name = name.as_str();
    // The record's CURRENT annotations, so the generation counter sees the
    // previous spec (ADR-0090). `set_metadata` merges a delta and never hands the
    // previous state back, so it is read here.
    let prev = store
        .inspect(name)
        .map(|v| v.annotations)
        .unwrap_or_default();
    let annotations = super::reconcile::stamp_annotation_delta(&prev, fields, k::VOLUME);
    store.set_metadata(name, &labels, &annotations)?;
    Ok(())
}

/// What the manifest asks of each Volume's `accessModes` that its consumers
/// in the same manifest break (ADR-0123 D4). On one node `ReadWriteOnce` and
/// `ReadWriteMany` mount alike, so only two modes say something here:
/// `ReadOnlyMany` (alone) refuses a mount without `readOnly: true`, and
/// `ReadWriteOncePod` refuses a second Pod. A consumer is a Pod (or a
/// Container) whose `spec.volumes[]` names the Volume by
/// `persistentVolumeClaim.claimName` or `source`. PURE.
pub(crate) fn access_mode_issues(docs: &[ManifestDoc]) -> Vec<String> {
    use serde_yaml::Value;
    let mut issues = Vec::new();
    let modes: std::collections::BTreeMap<&str, Vec<String>> = docs
        .iter()
        .filter(|d| d.kind == k::VOLUME)
        .filter_map(|d| {
            let m: Vec<String> = d
                .spec
                .get("accessModes")?
                .as_sequence()?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            (!m.is_empty()).then_some((d.metadata.name.as_str(), m))
        })
        .collect();
    if modes.is_empty() {
        return issues;
    }
    let mut once_pod: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
    for d in docs
        .iter()
        .filter(|d| d.kind == k::POD || d.kind == k::CONTAINER)
    {
        let pod = d.metadata.name.as_str();
        // Pod volume name → the Volume it names.
        let mut named: std::collections::BTreeMap<&str, &str> = Default::default();
        for v in d
            .spec
            .get("volumes")
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
        {
            let Some(local) = v.get("name").and_then(Value::as_str) else {
                continue;
            };
            let target = v
                .get("persistentVolumeClaim")
                .and_then(|p| p.get("claimName"))
                .or_else(|| v.get("source"))
                .and_then(Value::as_str);
            if let Some(t) = target.filter(|t| modes.contains_key(t)) {
                named.insert(local, t);
            }
        }
        let mut mounted: std::collections::BTreeSet<&str> = Default::default();
        for group in ["initContainers", "containers"] {
            for c in d
                .spec
                .get(group)
                .and_then(Value::as_sequence)
                .into_iter()
                .flatten()
            {
                for m in c
                    .get("volumeMounts")
                    .and_then(Value::as_sequence)
                    .into_iter()
                    .flatten()
                {
                    let Some(vol) = m
                        .get("name")
                        .and_then(Value::as_str)
                        .and_then(|n| named.get(n).copied())
                    else {
                        continue;
                    };
                    mounted.insert(vol);
                    let read_only = m.get("readOnly").and_then(Value::as_bool) == Some(true);
                    if modes[vol] == ["ReadOnlyMany"] && !read_only {
                        issues.push(super::po::tf(
                            "Volume '{volume}' is `ReadOnlyMany`, and {kind} '{pod}' mounts it at {path} without `readOnly: true`",
                            &[
                                ("volume", vol),
                                ("kind", &d.kind),
                                ("pod", pod),
                                ("path", m.get("mountPath").and_then(Value::as_str).unwrap_or("?")),
                            ],
                        ));
                    }
                }
            }
        }
        for vol in mounted {
            if modes[vol].iter().any(|m| m == "ReadWriteOncePod") {
                once_pod.entry(vol).or_default().push(pod.to_string());
            }
        }
    }
    for (vol, pods) in once_pod.into_iter().filter(|(_, p)| p.len() > 1) {
        issues.push(super::po::tf(
            "Volume '{volume}' is `ReadWriteOncePod`, and {n} Pods mount it: {pods}",
            &[
                ("volume", vol),
                ("n", &pods.len().to_string()),
                ("pods", &pods.join(", ")),
            ],
        ));
    }
    issues
}

/// What the manifest declares, for the reconciler.
pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: VolumeSpec = manifest::spec_of(doc)?;
    spec.check_share_exclusivity()?;
    spec.check_pool_exclusivity(&doc.metadata.name)?;
    spec.check_modes_and_reclaim(&doc.metadata.name)?;
    // Only a share WITH an owner is qualified. An unscoped one is a plain root
    // volume, and `actual()` names every root volume bare — qualifying it here
    // would leave a resource the plan can never match: eternal `Adopt` drift,
    // and a `--prune`/`destroy` that never reaches it.
    let name = match (spec.share_from(), doc.metadata.namespace.as_deref()) {
        (Some(_), Some(ns)) => scoped_plan_name(ns, &doc.metadata.name),
        _ => doc.metadata.name.clone(),
    };
    Ok(super::reconcile::Desired {
        kind: k::VOLUME.into(),
        // The FIELDS are computed from the document's own name: a share's
        // directory is `<parent>/shares/<ns>/<name>`, and the qualifier belongs
        // to the plan's identity, not to anything on disk.
        fields: {
            let mut f = desired_volume_fields(&doc.metadata.name, &spec)?;
            // `metadata.labels` of the document — see `network::desired`.
            if let Some(labels) = super::reconcile::user_labels_field(&doc.metadata.labels) {
                f.insert(super::reconcile::LABELS_FIELD.into(), labels);
            }
            f
        },
        name,
        converges: true,
        ownable: true,
    })
}

/// What is on the machine, for the reconciler.
pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    let store = VolumeStore::open(state_root())?;
    let mut out: Vec<super::reconcile::Actual> = store
        .list()?
        .into_iter()
        .map(|v| actual_of(v.name.clone(), &v))
        .collect();
    // The namespaced sub-tree, where every share lives. Enumerated in full — not
    // per document, the way the old `ShareVolume` adapter did — because that is
    // what makes a share prunable: a resource the plan cannot SEE is one
    // `--prune` can never remove, and the whole point of the merge was to give
    // shares the ownership a volume already had.
    for ns in store.namespaces() {
        let Ok(scoped) = VolumeStore::open_scoped(state_root(), &ns) else {
            continue;
        };
        for v in scoped.list()? {
            out.push(actual_of(scoped_plan_name(&ns, &v.name), &v));
        }
    }
    Ok(out)
}

fn actual_of(name: String, v: &delonix_volume::Volume) -> super::reconcile::Actual {
    {
        let v = v.clone();
        super::reconcile::Actual {
            kind: k::VOLUME.into(),
            name,
            fields: {
                let mut f = actual_volume_fields(&v);
                if let Some(labels) = super::reconcile::user_labels_field(&v.labels) {
                    f.insert(super::reconcile::LABELS_FIELD.into(), labels);
                }
                f
            },
            owner: v.labels.get(super::reconcile::STACK_LABEL).cloned(),
            last_applied: v
                .annotations
                .get(super::reconcile::LAST_APPLIED)
                .and_then(|raw| super::reconcile::decode_last_applied(raw)),
            // `reclaimPolicy: Retain` (the default, and what a record without
            // the label reads as) keeps the volume out of `--prune` and
            // `destroy` exactly as `delonix.io/protect` does; the reconciler
            // names which of the two kept it.
            protect: v.labels.contains_key(super::reconcile::PROTECT)
                || v.labels.get(RECLAIM_LABEL).map(String::as_str) != Some("Delete"),
        }
    }
}

// A CLI enum parsed once per invocation, not a hot path — the same
// justification `ImageCmd`/`VmSub` already carry. `Create` became the
// outlier once it absorbed `storage create`'s network-share flags and the
// `--parent` share flags (B5 CLI collapse).
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum VolumeCmd {
    /// Create a named volume.
    ///
    /// Two shapes, and a document may use only one: a driver + its options
    /// (`--driver`/`--opt`), or a quota'd slice of an already-existing volume
    /// (`--parent`) — the same two the `kind: Volume` manifest accepts as
    /// `nfs:`/`cifs:`/`webdav:` and `share:` blocks.
    Create {
        name: String,
        /// Volume driver: `local` (default, a plain local directory) | `nfs`
        /// | `cifs`/`smb` (Samba/Windows) | `webdav` (Nextcloud/ownCloud).
        ///
        /// Non-local drivers are configured entirely through `--opt` —
        /// the same idiom `docker volume create --driver <name> --opt k=v`
        /// uses, and one flag family instead of the two this used to have
        /// (`--type`+`--server`/`--share` for the network form, `--driver
        /// nfs`+`--device` for the raw one — the same information written
        /// twice two different ways).
        #[arg(long, default_value = "local", conflicts_with = "parent")]
        driver: String,
        /// Driver option, `key=value`. Repeatable. For `nfs`/`cifs`/`smb`/
        /// `webdav`: `server` (required — host/IP, or the base URL for
        /// `webdav`), `share` (required — NFS path, CIFS share name, or the
        /// WebDAV URL path), `username`, `password` (prefer
        /// `password-secret`), `password-secret` (vault secret with a
        /// `password` key), `ro=true` (mount read-only), `options` (extra
        /// mount options, e.g. `vers=4.1,soft`).
        #[arg(long = "opt", value_name = "KEY=VALUE", conflicts_with = "parent")]
        opt: Vec<String>,
        /// A size to watch (e.g. `2g`): `volume ls` says OVER past it. It does not stop the writes.
        #[arg(long)]
        quota: Option<String>,
        /// Usage percentage above which `ls`/`describe` flag a WARN (default 90).
        #[arg(long = "alert-pct")]
        alert_pct: Option<u8>,
        /// Carve this volume out of an ALREADY-EXISTING one (a quota'd,
        /// isolated subdirectory — what `kind: ShareVolume` used to be a Kind
        /// of its own for). Mounts nothing of its own: exclusive with
        /// `--driver`/`--opt`.
        #[arg(long, add = ArgValueCandidates::new(super::complete::volumes))]
        parent: Option<String>,
        /// Namespace that will own the volume (default: the unscoped root).
        #[arg(short = 'n', long, add = clap_complete::engine::ArgValueCandidates::new(super::complete::namespaces))]
        namespace: Option<String>,
        /// Allocate the volume in this storage pool (see `delonix get storagepools`).
        #[arg(
            long,
            requires = "size",
            conflicts_with_all = ["parent", "driver", "opt", "quota"]
        )]
        pool: Option<String>,
        /// Size asked of the pool (e.g. `10g`) — only with `--pool`.
        #[arg(long, requires = "pool")]
        size: Option<String>,
    },
    /// List the volumes.
    Ls {
        /// Print only the names.
        #[arg(short = 'q', long)]
        quiet: bool,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
        // Without it the listing is exactly what it always was — the scoped
        // sub-tree is deliberately invisible to `VolumeStore::list`, and
        // widening the default would add rows to everyone's `volume ls`. In a
        // `//` comment and not a second paragraph: the catalog looks the
        // rendered help up VERBATIM, so a multi-paragraph `long_help` comes out
        // untranslated under `--l18n=pt`.
        /// Show this namespace's volumes instead of the unscoped ones.
        #[arg(short = 'n', long, conflicts_with = "all_namespaces", add = clap_complete::engine::ArgValueCandidates::new(super::complete::namespaces))]
        namespace: Option<String>,
        /// Every namespace at once, plus the unscoped root — a share that
        /// exists and is invisible is how an operator removes its parent
        /// believing nothing hangs off it (B5 CLI collapse: `sharevolume ls`
        /// always listed this way; `volume ls` now can too).
        #[arg(short = 'A', long = "all-namespaces")]
        all_namespaces: bool,
    },
    /// Details of a volume (includes real on-disk usage).
    Inspect {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        name: String,
        /// Output format: `table` (default, the historical text) or `json` (ADR-0005)
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// Readable detail of one or more volumes, `kubectl describe` style.
    ///
    /// For humans; use `inspect` for the usual compact view.
    Describe {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::volumes))]
        names: Vec<String>,
        /// Namespace that owns them (default: the unscoped root).
        #[arg(short = 'n', long, add = clap_complete::engine::ArgValueCandidates::new(super::complete::namespaces))]
        namespace: Option<String>,
    },
    /// Remove a volume.
    ///
    /// Refuses while a container or a share carved out of it still references
    /// it (use `--force` to remove it anyway).
    Rm {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::volumes))]
        names: Vec<String>,
        /// Remove it even with live references — DESTROYS the data of whatever
        /// is still using it.
        #[arg(short = 'f', long)]
        force: bool,
        /// ALSO destroy the storage this volume was provisioned with on a
        /// remote NAS (`spec.provision`). Irreversible, and on another machine.
        /// Refused for a volume that only mounts a share someone else made.
        #[arg(long = "destroy-remote")]
        destroy_remote: bool,
        /// Also delete the data of a SHARE (a volume with a `--parent`) — the
        /// subdirectory it points at survives by default (the parent's data
        /// is not this command's to destroy). Refused on a volume that is not
        /// a share: its own removal already takes its data with it.
        #[arg(long = "purge-data")]
        purge_data: bool,
        /// Namespace that owns it (default: the unscoped root).
        #[arg(short = 'n', long, add = clap_complete::engine::ArgValueCandidates::new(super::complete::namespaces))]
        namespace: Option<String>,
    },
    /// DESTROY every local volume that nothing references.
    ///
    /// **This deletes data.** It only takes a volume that is unreferenced by any
    /// container (running OR stopped), is not a share carved out of another
    /// volume, was not provisioned on a remote NAS, and uses the `local` driver.
    /// Anything else is kept and the reason is printed — a prune that silently
    /// skips is worse than one that refuses.
    Prune {
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short = 'f', long)]
        force: bool,
        /// Say what would be destroyed, and destroy nothing.
        #[arg(long)]
        dry_run: bool,
        /// Sweep the volumes owned by THIS namespace, and nothing else.
        ///
        /// This is the teardown primitive: when a tenant is deleted its volumes
        /// stay on disk under its own namespace, where an unscoped prune never
        /// looks. Refused for a namespace that owns no volume — a filter that
        /// silently matches nothing is how a cleanup is believed to have run.
        #[arg(long, conflicts_with = "all_namespaces")]
        namespace: Option<String>,
        /// Sweep the unscoped root AND every namespace.
        #[arg(short = 'A', long = "all-namespaces")]
        all_namespaces: bool,
    },
    /// Exit 0 if the volume exists, 1 if not (prints nothing).
    Exists {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        name: String,
    },
    /// Export a volume's contents as an uncompressed tar, to a file or stdout.
    ///
    /// `podman volume export`: packs the volume's data directory into a tar that an operator can archive or pipe into `volume import` on another host. Refuses to write the archive to a terminal — redirect stdout or use `-o <PATH>`.
    Export {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        name: String,
        /// Write to this file instead of stdout.
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Extract a tar INTO an existing volume.
    ///
    /// `podman volume import`: the volume must already exist (create it with `volume create`). The archive may be a plain or a gzip-compressed tar — the compression is detected from the file's magic bytes — and its contents are extracted on top of whatever the volume already holds.
    Import {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        name: String,
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
    },
    /// Print the host path of a volume's data directory (`podman volume mount`).
    Mount {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        name: String,
    },
    /// Counterpart of `mount`; a no-op here because volumes are plain directories.
    ///
    /// `podman volume unmount` drops the fuse-overlayfs mount Podman may set up for a volume. A Delonix volume is a plain host directory with nothing to actively unmount, so this checks the volume exists, prints nothing and exits 0 — kept for script parity.
    #[command(visible_alias = "umount")]
    Unmount {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        name: String,
    },
    /// Apply the `kind: Volume` documents from a manifest (idempotent by name).
    Apply {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
    /// Point-in-time snapshots of a volume (tar.gz under the volume; safe in rootless).
    Snapshot {
        /// Namespace that owns the volume (default: the unscoped root).
        #[arg(short = 'n', long, global = true, add = ArgValueCandidates::new(super::complete::namespaces))]
        namespace: Option<String>,
        #[command(subcommand)]
        action: SnapshotCmd,
    },
}

/// `delonix volume snapshot` — crash-consistent (taken with the workload
/// running). For application consistency (e.g. a DB), stop/dump the consumer
/// first. In rootless the tar runs in a mapped userns (effective owner of the
/// subuid files) — see `runtime::reexec_mapped`/`__volsnap`.
#[derive(clap::Subcommand)]
pub enum SnapshotCmd {
    /// Create a snapshot NOW (default name: UTC timestamp).
    Create {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        volume: String,
        /// Snapshot name (default: `YYYYMMDD-HHMMSS`).
        #[arg(long)]
        name: Option<String>,
    },
    /// List the snapshots of a volume.
    Ls {
        /// Volume to query (omit for the snapshots of ALL).
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        volume: Option<String>,
    },
    /// Restore a snapshot INTO the volume (replaces the current data — stop the
    /// consumers first).
    Restore {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        volume: String,
        /// Snapshot name (see `snapshot ls`).
        snap: String,
    },
    /// Delete a snapshot.
    Rm {
        #[arg(add = ArgValueCandidates::new(super::complete::volumes))]
        volume: String,
        snap: String,
    },
}

pub fn run(action: VolumeCmd) -> Result<()> {
    let store = VolumeStore::open(state_root())?;
    match action {
        VolumeCmd::Create {
            name,
            driver,
            opt,
            quota,
            alert_pct,
            parent,
            namespace,
            pool,
            size,
        } => cmd_create(
            &store,
            &name,
            CreateArgs {
                driver,
                opt,
                quota,
                alert_pct,
                parent,
                namespace,
                pool,
                size,
            },
        ),
        VolumeCmd::Ls {
            output,
            namespace,
            all_namespaces,
            quiet,
        } => cmd_ls(&store, output, namespace.as_deref(), all_namespaces, quiet),
        VolumeCmd::Inspect { name, output } => cmd_inspect(&store, &name, output),
        VolumeCmd::Describe { names, namespace } => {
            cmd_describe(&store, &names, namespace.as_deref())
        }
        VolumeCmd::Rm {
            names,
            force,
            destroy_remote,
            purge_data,
            namespace,
        } => super::container::for_each_id(&names, |name| {
            let ns = namespace.as_deref();
            let missing = volume_lookup(&store, name, ns).err();
            if super::container::rm_force_skips(force, missing.as_ref()) {
                return Ok(());
            }
            cmd_rm_with(&store, name, force, destroy_remote, purge_data, ns)
        }),
        VolumeCmd::Prune {
            force,
            namespace,
            all_namespaces,
            dry_run,
        } => cmd_prune(&store, force, namespace, all_namespaces, dry_run),
        VolumeCmd::Exists { name } => cmd_exists(&store, &name),
        VolumeCmd::Export { name, output } => cmd_export(&store, &name, output.as_deref()),
        VolumeCmd::Import { name, file } => cmd_import(&store, &name, &file),
        VolumeCmd::Mount { name } => cmd_mount(&store, &name),
        VolumeCmd::Unmount { name } => cmd_unmount(&store, &name),
        VolumeCmd::Snapshot { namespace, action } => {
            cmd_snapshot(&in_namespace(namespace.as_deref())?, action)
        }
        VolumeCmd::Apply { file } => {
            let path = manifest::resolve_path(file)?;
            let docs = manifest::load(&path)?;
            apply(&docs)
        }
    }
}

/// Applies the `kind: Volume` documents (`create`/`create_with` are already
/// idempotent by name — no separate existence check needed).
/// Dry-run: the spec with every `#[serde(default)]` materialized.
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: VolumeSpec = manifest::spec_of(doc)?;
    let share = spec.net_share()?;
    // With a network-share block, the driver and device are DERIVED from it.
    // Printing the struct's `driver: local` default next to an `nfs:` block
    // would read as a contradiction — and a dry-run exists to say what will
    // actually be applied, not what the struct happens to default to.
    let derived = match share {
        Some((kind, block)) => Some(super::storage::share_mount(
            &doc.metadata.name,
            kind,
            block,
        )?),
        None => None,
    };
    let mut v = serde_yaml::to_value(&spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))?;
    if let (Some(m), serde_yaml::Value::Mapping(map)) = (derived, &mut v) {
        map.insert(
            serde_yaml::Value::from("driver"),
            serde_yaml::Value::from(m.driver),
        );
        map.insert(
            serde_yaml::Value::from("device"),
            serde_yaml::Value::from(m.device),
        );
        map.insert(
            serde_yaml::Value::from("mountOptions"),
            match m.options {
                Some(o) => serde_yaml::Value::from(o),
                None => serde_yaml::Value::Null,
            },
        );
    }
    Ok(v)
}

pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    let store = VolumeStore::open(state_root())?;
    for doc in manifest::of_kind(docs, k::VOLUME) {
        let name = &doc.metadata.name;
        let spec: VolumeSpec = manifest::spec_of(doc)?;
        spec.check_share_exclusivity()?;
        spec.check_pool_exclusivity(name)?;
        spec.check_modes_and_reclaim(name)?;
        // A volume in a storage pool is allocated by the pool's driver; the
        // one implementation is `storage_pool::ensure_volume`, which the CLI's
        // `--pool` calls too.
        if let (Some(pool), Some(size)) = (spec.pool.as_deref(), spec.size.as_deref()) {
            super::storage_pool::ensure_volume(
                &store,
                &VolumeId::new(None, name),
                pool,
                size,
                spec.alert_pct,
            )?;
            println!("volume/{name}: {}", super::po::t("ensured"));
            continue;
        }
        // A share is carved out of another volume instead of being created here:
        // it mounts nothing, and the directory it points at belongs to the
        // parent. `sharevolume` owns that path — this is the same delegation
        // `kind: Storage` got when it became the `nfs:` block, and it keeps ONE
        // implementation of a share rather than a second one that would have to
        // agree with the CLI's.
        if let Some(from) = spec.share_from() {
            // Absent `metadata.namespace` = the unscoped root, the SAME
            // reading the imperative path gives an absent `--namespace`: the
            // two entry points must not disagree about where an unowned share
            // is written, or one manifest and one command produce two volumes.
            super::sharevolume::apply_share(
                name,
                from,
                spec.quota.as_deref(),
                spec.alert_pct,
                doc.metadata.namespace.as_deref(),
            )?;
            continue;
        }
        // A network share (`spec.nfs`/`cifs`/`webdav`) IS this volume's driver
        // and device — the friendly declaration that `kind: Storage` used to own.
        // The credentials file is written here and only here: computing the
        // mount is pure precisely so a `plan`/`--dry-run` can describe it
        // without creating anything.
        // Provisioning runs FIRST and its result feeds the mount below: the
        // `server` is the NAS that was just provisioned and the `share` is the
        // mountpoint it reported. Deriving both means the mount cannot end up
        // pointing at a different machine, or at a path the appliance does not
        // actually use, the way a second hand-written `nfs:` block could.
        let provisioned = match &spec.provision {
            Some(p) => match &p.truenas {
                Some(t) => Some(super::provision::run_truenas(t)?),
                None => {
                    return Err(delonix_model::Error::Invalid(
                        super::po::t("spec.provision needs a target block (today: `truenas:`)")
                            .into(),
                    ))
                }
            },
            None => None,
        };
        // Report the NAS side as soon as it exists, BEFORE the local mount is
        // attempted. The mount needs CAP_SYS_ADMIN and fails in a plain
        // rootless session — and an apply that dies there having silently
        // created a dataset, a quota and an export on somebody's NAS would
        // leave the operator with no idea that anything was made at all. What
        // is printed is what the appliance reports it is enforcing, not what
        // the manifest asked for.
        if let Some(p) = &provisioned {
            // Adoption is not free: the quota of whatever was found gets
            // aligned to the manifest. Nothing on the NAS marks a dataset as
            // ours, so a name that belongs to something else is re-capped
            // silently unless this says so.
            if p.adopted {
                super::output::warn(&super::po::tf(
                    "volume '{name}': the dataset {ds} already existed and was adopted — its quota now follows this manifest",
                    &[("name", name), ("ds", &p.share)],
                ));
            }
            println!(
                "volume/{name}: {} {}:{} ({}, {})",
                super::po::t("provisioned"),
                p.server,
                p.share,
                match p.quota {
                    Some(b) =>
                        super::po::tf("quota {size}", &[("size", &super::output::fmt_size(b))]),
                    None => super::po::t("no quota").to_string(),
                },
                match p.available {
                    Some(b) =>
                        super::po::tf("{size} free", &[("size", &super::output::fmt_size(b))]),
                    None => super::po::t("free space unknown").to_string(),
                },
            );
        }
        let derived_share;
        let effective_share = match (&provisioned, spec.net_share()?) {
            // Provisioned and NOT separately declared: the share block is
            // built from what the NAS reported — but ONLY when an export was
            // actually asked for. `provision:` with no `share:` provisions the
            // dataset and exports nothing, so deriving a mount here would try
            // to mount an export that does not exist and fail with the NAS
            // refusing a path it never published.
            (Some(p), None) if p.exported => {
                derived_share = super::storage::NetShareSpec {
                    server: p.server.clone(),
                    share: p.share.clone(),
                    username: None,
                    password: None,
                    password_secret: None,
                    read_only: false,
                    mount_options: None,
                };
                Some(("nfs", &derived_share))
            }
            // Both: the explicit block wins for credentials and mount options,
            // but it must not name a DIFFERENT export — that is two answers to
            // where the data lives, and picking one silently is how a volume
            // ends up mounted somewhere nothing was provisioned.
            (Some(p), Some((kind, block))) => {
                if block.server != p.server || block.share != p.share {
                    return Err(delonix_model::Error::Invalid(super::po::tf(
                        "volume '{name}': spec.{kind} points at {given}, but spec.provision made {made} — remove the server/share from the block and let it be derived, or provision what you are mounting",
                        &[
                            ("name", name),
                            ("kind", kind),
                            ("given", &format!("{}:{}", block.server, block.share)),
                            ("made", &format!("{}:{}", p.server, p.share)),
                        ],
                    )));
                }
                Some((kind, block))
            }
            // Provisioned without an export: nothing to mount, so the volume
            // is whatever the manifest otherwise says (a plain local one).
            (Some(_), None) => None,
            (None, other) => other,
        };
        let (driver, device, options) = match effective_share {
            Some((kind, block)) => {
                // A typo inside the block was refused by the load already
                // (`warn_unknown_nested`), before anything here ran.
                super::storage::ensure_share_credentials(name, kind, block)?;
                let m = super::storage::share_mount(name, kind, block)?;
                (m.driver, Some(m.device), m.options)
            }
            None => (
                spec.driver.clone(),
                spec.device.clone(),
                spec.options.clone(),
            ),
        };
        create_volume(
            &store,
            None,
            name,
            &driver,
            device,
            options,
            spec.quota.clone(),
            spec.alert_pct,
        )?;
        // Stamp WHO provisioned this and where. It is the ownership mark that
        // `--destroy-remote` needs: without it there is no claim, and a volume
        // that merely mounts a share made by someone else can never take that
        // share down with it. References only — the secret is named, not copied.
        if let Some(t) = spec.provision.as_ref().and_then(|p| p.truenas.as_ref()) {
            let mut stamp = super::provision::Provenance::of(t);
            let previous = store.inspect(name).ok().and_then(|v| {
                v.annotations
                    .get(super::provision::PROVENANCE_ANNOTATION)
                    .cloned()
            });
            let adopted = provisioned.as_ref().is_some_and(|p| p.adopted);
            stamp.created =
                super::provision::created_by_delonix(previous.as_deref(), adopted, &stamp);
            let prov = serde_json::to_string(&stamp)
                .map_err(|e| Error::Invalid(format!("could not record the provisioning: {e}")))?;
            // Same mechanism the reconciler already uses to stamp
            // `delonix.io/last-applied` on this very Kind — no second way to
            // write a volume's metadata.
            store.set_metadata(
                name,
                &[],
                &[(
                    super::provision::PROVENANCE_ANNOTATION.to_string(),
                    Some(prov),
                )],
            )?;
        }
        println!("volume/{name}: {}", super::po::t("ensured"));
    }
    // The documents' own labels, for the path that does not stamp — see
    // `network::apply`. The plan name is the one `desired` gives, so a share
    // is found in its namespace's store.
    for doc in manifest::of_kind(docs, k::VOLUME) {
        let own = super::reconcile::user_labels_field(&doc.metadata.labels);
        let labels = super::reconcile::labels_delta(None, own.as_deref());
        if labels.is_empty() {
            continue;
        }
        let (store, name) = store_for_plan_name(&desired(doc)?.name)?;
        if store.inspect(&name).is_ok() {
            store.set_metadata(&name, &labels, &[])?;
        }
    }
    Ok(())
}

/// The store of the namespace a command names, or the unscoped root.
fn in_namespace(namespace: Option<&str>) -> Result<VolumeStore> {
    Ok(match namespace {
        Some(ns) => VolumeStore::open_scoped(state_root(), ns)?,
        None => VolumeStore::open(state_root())?,
    })
}

#[allow(clippy::too_many_arguments)]
fn create_volume(
    store: &VolumeStore,
    namespace: Option<&str>,
    name: &str,
    driver: &str,
    device: Option<String>,
    options: Option<String>,
    quota: Option<String>,
    alert_pct: Option<u8>,
) -> Result<delonix_volume::Volume> {
    // VALIDATE BEFORE CREATING. This used to create the volume first and parse
    // `--quota` after, so `volume create v --quota abc` exited 1 with "invalid
    // quota" while leaving a REAL volume `v` behind — with no quota at all. A
    // control plane that retries on the non-zero exit then reuses that unlimited
    // volume, and the quota it asked for is silently absent forever.
    let quota_bytes = match quota {
        Some(q) => Some(parse_size_bytes(&q).ok_or_else(|| {
            delonix_model::Error::Invalid(super::po::tf("invalid quota: {q}", &[("q", &q)]))
        })?),
        None => None,
    };
    let existed = store.inspect(name).is_ok();
    let vol = if driver == "local" && device.is_none() && options.is_none() {
        store.create(name)?
    } else {
        store.create_with(name, driver, device, options)?
    };
    if quota_bytes.is_some() || alert_pct.is_some() {
        store.set_quota(name, quota_bytes, alert_pct, false)?;
    }
    if !existed {
        let label = VolumeId::new(namespace, &vol.name).to_string();
        delonix_node::events::emit(
            &state_root(),
            "volume",
            "create",
            &label,
            &label,
            Some(&vol.driver),
        );
    }
    Ok(vol)
}

/// Everything `VolumeCmd::Create` can carry — one struct so `cmd_create`
/// takes one argument instead of six, and so the two creation shapes (a
/// driver + its `--opt`s, or a `--parent` share) stay readable as one
/// function instead of an unwieldy call site.
struct CreateArgs {
    driver: String,
    opt: Vec<String>,
    quota: Option<String>,
    alert_pct: Option<u8>,
    parent: Option<String>,
    namespace: Option<String>,
    pool: Option<String>,
    size: Option<String>,
}

/// The four network drivers `--opt` configures. `local` is not here on
/// purpose: it takes none, and that absence is what makes `--opt` with
/// `--driver local` a mistake worth refusing instead of silently ignoring.
const NETWORK_DRIVERS: [&str; 4] = ["nfs", "cifs", "smb", "webdav"];

/// The `--opt` keys a network driver understands. Checked against every key
/// given — an unrecognised one (`--opt serevr=...`) is far more often a typo
/// than a driver-specific extension nobody documented, and this repo's rule
/// is to refuse that, never guess past it.
const NETWORK_OPT_KEYS: [&str; 7] = [
    "server",
    "share",
    "username",
    "password",
    "password-secret",
    "ro",
    "options",
];

/// Parses `--opt key=value` (repeatable) into a map, refusing anything that
/// is not `key=value` or whose key a network driver does not understand.
fn parse_driver_opts(opt: &[String]) -> Result<std::collections::BTreeMap<String, String>> {
    let mut map = std::collections::BTreeMap::new();
    for spec in opt {
        let Some((k, v)) = spec.split_once('=') else {
            return Err(Error::Invalid(super::po::tf(
                "invalid --opt '{spec}' (use key=value)",
                &[("spec", spec)],
            )));
        };
        if !NETWORK_OPT_KEYS.contains(&k) {
            return Err(Error::Invalid(super::po::tf(
                "unknown --opt key '{k}' — one of: {keys}",
                &[("k", k), ("keys", &NETWORK_OPT_KEYS.join(", "))],
            )));
        }
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

/// `volume create` — dispatches on which of the two shapes was given.
/// `clap`'s `conflicts_with` on `--parent` already rules out a mix with
/// `--driver`/`--opt`; this just picks the one that is left.
fn cmd_create(store: &VolumeStore, name: &str, a: CreateArgs) -> Result<()> {
    // `clap` already requires the two together and keeps them apart from the
    // other shapes; the same function the manifest's `pool:` calls.
    if let (Some(pool), Some(size)) = (a.pool.as_deref(), a.size.as_deref()) {
        let id = VolumeId::new(a.namespace.as_deref(), name);
        let store = &in_namespace(a.namespace.as_deref())?;
        let vol = super::storage_pool::ensure_volume(store, &id, pool, size, a.alert_pct)?;
        println!("{}", vol.name);
        return Ok(());
    }
    if let Some(from) = a.parent {
        // The parent has to exist and be reachable from the UNSCOPED store —
        // same rule `apply_share` already enforces for the manifest path.
        // No `--namespace` means NO owner — the unscoped root, which is what
        // `describe`/`rm`'s own `-n` help has always promised as their default
        // and where a plain `volume create` already writes. Defaulting to
        // `default` here was ACH-001: the write landed in a namespace nobody
        // named and the three unflagged read commands then said the share did
        // not exist. `--namespace <t>` is untouched — that is the isolation
        // this flag exists for (two tenants, a `db` each).
        super::sharevolume::apply_share(
            name,
            &from,
            a.quota.as_deref(),
            a.alert_pct,
            a.namespace.as_deref(),
        )?;
        return Ok(());
    }
    let opts = parse_driver_opts(&a.opt)?;
    if a.driver == "local" {
        if let Some(k) = opts.keys().next() {
            return Err(Error::Invalid(super::po::tf(
                "--opt {k}=... was given with --driver local, which takes no options — --opt only applies to nfs/cifs/smb/webdav",
                &[("k", k)],
            )));
        }
        let namespace = a.namespace.as_deref();
        let vol = create_volume(
            &in_namespace(namespace)?,
            namespace,
            name,
            "local",
            None,
            None,
            a.quota,
            a.alert_pct,
        )?;
        println!("{}", vol.name);
        return Ok(());
    }
    if !NETWORK_DRIVERS.contains(&a.driver.as_str()) {
        return Err(Error::Invalid(super::po::tf(
            "unknown volume driver '{driver}' — one of: local, {drivers}",
            &[
                ("driver", &a.driver),
                ("drivers", &NETWORK_DRIVERS.join(", ")),
            ],
        )));
    }
    // Its credentials file is named after the volume alone, so two namespaces
    // would share one.
    if a.namespace.is_some() {
        return Err(Error::Invalid(super::po::tf(
            "--namespace does not go with --driver {driver} yet — create the network volume without it and give the namespace a share of it (--parent)",
            &[("driver", &a.driver)],
        )));
    }
    let server = opts.get("server").cloned().ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "--driver {driver} needs --opt server=<host>",
            &[("driver", &a.driver)],
        ))
    })?;
    let share = opts.get("share").cloned().ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "--driver {driver} needs --opt share=<path>",
            &[("driver", &a.driver)],
        ))
    })?;
    let spec = super::storage::NetShareSpec {
        server,
        share,
        username: opts.get("username").cloned(),
        password: opts.get("password").cloned(),
        password_secret: opts.get("password-secret").cloned(),
        read_only: matches!(opts.get("ro").map(String::as_str), Some("true") | Some("1")),
        mount_options: opts.get("options").cloned(),
    };
    super::storage::ensure_share_credentials(name, &a.driver, &spec)?;
    let m = super::storage::share_mount(name, &a.driver, &spec)?;
    let vol = create_volume(
        store,
        None,
        name,
        &m.driver,
        Some(m.device.clone()),
        m.options,
        a.quota,
        a.alert_pct,
    )?;
    println!(
        "{}",
        super::po::tf(
            "volume '{name}' created and mounted ({driver} · {device})",
            &[
                ("name", &vol.name),
                ("driver", &m.driver),
                ("device", &m.device)
            ],
        )
    );
    Ok(())
}

/// `volume ls -o json` row (ADR-0005): stable keys mirroring the table columns.
#[derive(serde::Serialize)]
struct VolumeLsRow {
    name: String,
    driver: String,
    mountpoint: String,
    /// On-disk usage in bytes — `null`, never a lying `0`, when the walk could
    /// not read everything (the normal rootless case: a mapped-subuid `_data`
    /// dir a managed database `chmod 700`'d) and `measured_usage`'s mapped
    /// re-exec fallback was unavailable either. See `Usage::is_complete`.
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    /// Names of containers whose `mounts` resolve to this volume's
    /// mountpoint — `None` only when the container store itself could not be
    /// read, never a lying empty list (see `volume_user_names`).
    #[serde(skip_serializing_if = "Option::is_none")]
    used_by: Option<Vec<String>>,
    /// Absent unless a namespace was asked for — an unscoped volume belongs to
    /// no tenant, and emitting `null` on every row of the common case is a
    /// field that says nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
    /// The volume this one is a share of, if any (B5 CLI collapse — folds in
    /// what `sharevolume ls -o json`'s `storage` field used to be the only
    /// place to read).
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    /// The storage pool the volume is allocated in, if any (ADR-0067).
    #[serde(skip_serializing_if = "Option::is_none")]
    pool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_bytes: Option<u64>,
}

/// Bare container names whose `mounts` resolve to `mountpoint` — the reverse
/// of `VolumeStore::resolve_spec`, which sets `Mount.source` to EXACTLY the
/// volume's `mountpoint` for a named-volume `-v` (never for a bind mount,
/// which keeps the caller's own host path). `None` only when the container
/// store could not be read, matching the same "no users" vs "could not tell"
/// distinction `network.rs`'s `attached_containers`/`network_user_names`
/// already draw for the same reason: a view read before a destructive `rm`
/// must not let the two collapse into the same cell.
fn volume_user_names(mountpoint: &str) -> Option<Vec<String>> {
    let store = delonix_state::Store::open(state_root().join("containers")).ok()?;
    let cs = store.list().ok()?;
    Some(
        cs.into_iter()
            .filter(|c| c.mounts.iter().any(|m| m.source == mountpoint))
            .map(|c| c.name)
            .collect(),
    )
}

/// Compact, table-cell form of a measured usage: a plain size when complete,
/// `">= <size>"` when the walk was incomplete. `fmt_measured`'s full sentence
/// ("unknown (>= X, N dir(s) unreadable — run as the data's owner)") is right
/// for `describe`'s one-field-per-line layout; it would blow out a `ls` row
/// next to four other columns, so this is a second, narrower rendering of the
/// SAME `Usage` value — not a second measurement.
pub(crate) fn fmt_size_cell(u: &delonix_volume::Usage) -> String {
    if u.is_complete() {
        output::fmt_size(u.bytes)
    } else {
        format!(">= {}", output::fmt_size(u.bytes))
    }
}

fn cmd_ls(
    store: &VolumeStore,
    format: output::OutputFormat,
    namespace: Option<&str>,
    all_namespaces: bool,
    quiet: bool,
) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    // Without a flag this is EXACTLY what it always was: `VolumeStore::list`
    // deliberately does not see the scoped sub-tree, and widening the default
    // would silently add rows to everyone's `volume ls`.
    //
    // With `-n`/`-A`, the question is a different one — «what does this
    // tenant have» / «what exists on this node, everywhere» — and `list_all`
    // is the call that answers it, because it returns the owner attached to
    // each record. `-A` is what makes a share invisible to no listing: a
    // share that exists and cannot be seen is how an operator removes its
    // parent believing nothing hangs off it (B5 CLI collapse — `sharevolume
    // ls` always listed every namespace this way).
    // `Option<String>` and not a flattened `String`: `None` is the unscoped
    // root and it is NOT the namespace called `default`. Collapsing the two
    // into an empty string is what made `-A` print `default` next to a volume
    // that has no owner at all — the same conflation on the READ side that
    // ACH-001 was on the write side, and in the one view whose whole job is to
    // let an operator tell the owners apart before removing a parent.
    let vols: Vec<(Option<String>, delonix_volume::Volume)> = if all_namespaces {
        store
            .list_all()?
            .into_iter()
            .map(|ov| (ov.namespace, ov.volume))
            .collect()
    } else {
        match namespace {
            None => store.list()?.into_iter().map(|v| (None, v)).collect(),
            Some(ns) => store
                .list_all()?
                .into_iter()
                .filter(|ov| ov.namespace.as_deref() == Some(ns))
                .map(|ov| (Some(ns.to_string()), ov.volume))
                .collect(),
        }
    };
    // JSON wins over `--quiet`, as in `image ls` and `container ps`.
    if quiet && format != output::OutputFormat::Json {
        for (_, v) in &vols {
            println!("{}", v.name);
        }
        return Ok(());
    }
    if format == output::OutputFormat::Json {
        let rows: Vec<VolumeLsRow> = vols
            .into_iter()
            .map(|(ns, v)| {
                let usage = measured_usage(std::path::Path::new(&v.mountpoint));
                let used_by = volume_user_names(&v.mountpoint);
                VolumeLsRow {
                    name: v.name,
                    driver: v.driver,
                    mountpoint: v.mountpoint,
                    size_bytes: usage.is_complete().then_some(usage.bytes),
                    used_by,
                    namespace: ns,
                    parent: v.parent,
                    pool: v.pool,
                    quota_bytes: v.quota_bytes,
                }
            })
            .collect();
        return output::print_json(&rows);
    }
    let mut t = output::Table::new(&[
        "NAME",
        "DRIVER",
        "PARENT",
        "MOUNTPOINT",
        "SIZE",
        "QUOTA",
        "ALERT",
        "USED BY",
        "NAMESPACE",
    ]);
    let filtered = namespace.is_some() || all_namespaces;
    for (ns, v) in vols {
        let usage = measured_usage(std::path::Path::new(&v.mountpoint));
        let used_by = match volume_user_names(&v.mountpoint) {
            None => "?".to_string(),
            Some(names) if names.is_empty() => "-".to_string(),
            Some(names) => names.join(", "),
        };
        let qs = store.quota_state_at_checked(
            std::path::Path::new(&v.mountpoint),
            v.quota_bytes,
            v.alert_pct,
        );
        t.row(vec![
            v.name,
            v.driver,
            v.parent.unwrap_or_else(|| "-".to_string()),
            v.mountpoint,
            fmt_size_cell(&usage),
            v.quota_bytes
                .map(output::fmt_size)
                .unwrap_or_else(|| "-".to_string()),
            alert_cell(&usage, &qs),
            used_by,
            // `<none>` is the label `OwnedVolume::owner` already gives the
            // unscoped root, and `valid_name` refuses the brackets, so it can
            // never be read as a namespace someone created. Only under a
            // filter: unfiltered, every row IS the root and a column of
            // `<none>` would just push the informative ones off the screen
            // (`drop_uninformative` drops the `-` that `namespace_cell` gives).
            match &ns {
                None if filtered => delonix_volume::OwnedVolume::NO_OWNER.to_string(),
                _ => output::namespace_cell(ns.as_deref().unwrap_or_default(), filtered),
            },
        ]);
    }
    t.drop_uninformative().print();
    Ok(())
}

/// The `ALERT` cell: `?` when the measurement is incomplete AND the quota
/// engine could not decide either (the honest "cannot tell" — never a `-`
/// that reads as "fine"), `OVER`/`WARN`/`-` otherwise. Mirrors the
/// `sharevolume ls` rendering this folds in (B5 CLI collapse).
fn alert_cell(usage: &delonix_volume::Usage, qs: &delonix_volume::QuotaState) -> String {
    if !usage.is_complete() && !qs.measured {
        "?".to_string()
    } else if qs.above_quota {
        "OVER".to_string()
    } else if qs.in_alert {
        "WARN".to_string()
    } else {
        "-".to_string()
    }
}

/// On-disk usage, with the quota denominator when present: `"1.5 KiB"` or
/// `"1.5 KiB / 2.0 GiB (0%)"`. **Pure** function (the real `usage`/`quota_bytes`
/// come from the store) so the percentage arithmetic is testable — including
/// quota 0, which cannot divide by zero.
fn fmt_usage(used: u64, quota: Option<u64>) -> String {
    match quota {
        Some(q) if q > 0 => {
            let pct = (used as f64 / q as f64 * 100.0).round() as u64;
            format!(
                "{} / {} ({pct}%)",
                output::fmt_size(used),
                output::fmt_size(q)
            )
        }
        // Quota 0 = no space at all; printing "(inf%)" would be worse than just usage.
        Some(_) => format!("{} / 0 B", output::fmt_size(used)),
        None => output::fmt_size(used),
    }
}

/// `volume describe` — readable detail in `kubectl describe` style.
/// Complements `inspect` (the usual compact view, stable for scripts).
fn cmd_describe(store: &VolumeStore, names: &[String], namespace: Option<&str>) -> Result<()> {
    let scoped;
    let store = match namespace {
        Some(ns) => {
            scoped = VolumeStore::open_scoped(state_root(), ns)?;
            &scoped
        }
        None => store,
    };
    for (i, name) in names.iter().enumerate() {
        let v = store.inspect(name)?;
        if i > 0 {
            println!();
        }
        describe_one(store, &v);
    }
    Ok(())
}

fn describe_one(store: &VolumeStore, v: &delonix_volume::Volume) {
    let mut d = output::Describe::new();
    d.field("Name", &v.name);
    // A share (`--parent`) mounts nothing of its own — driver/device/options
    // describe a MOUNT, and there is none to describe here (B5 CLI collapse:
    // this is the "Storage"/parent field `sharevolume describe` used to be
    // the only place to see).
    d.field_opt("Parent", v.parent.as_deref());
    d.field_opt("Pool", v.pool.as_deref());
    if v.parent.is_none() {
        d.field("Driver", &v.driver);
    }
    // The same block `container describe` prints: without it a label on this
    // record — the stack that owns it included — was visible nowhere.
    if v.labels.is_empty() {
        d.field("Labels", "<none>");
    } else {
        d.section("Labels");
        for (k, val) in &v.labels {
            d.item(format!("{k}={val}"));
        }
    }
    d.field("Mountpoint", &v.mountpoint);
    d.field("Created", output::fmt_local(v.created_unix));
    d.field("Age", output::fmt_age(v.created_unix));
    let usage = measured_usage(std::path::Path::new(&v.mountpoint));
    d.field("Usage", fmt_measured(usage, v.quota_bytes));
    d.field(
        "Quota",
        v.quota_bytes
            .map(output::fmt_size)
            .unwrap_or_else(|| "<none>".into()),
    );
    if v.quota_bytes.is_some() || v.alert_pct.is_some() {
        let qs = store.quota_state_at_checked(
            std::path::Path::new(&v.mountpoint),
            v.quota_bytes,
            v.alert_pct,
        );
        d.field(
            "Alert",
            if qs.above_quota {
                "OVER QUOTA".to_string()
            } else if qs.in_alert {
                "near quota".to_string()
            } else if !usage.is_complete() && !qs.measured {
                "? (measurement incomplete)".to_string()
            } else {
                "ok".to_string()
            },
        );
    }
    d.field_opt("Alert at", v.alert_pct.map(|p| format!("{p}%")));
    // Only exist in the `nfs` driver — omitted entirely for `local`.
    d.field_opt("Device", v.device.as_deref());
    d.field_opt("Options", v.options.as_deref());
    if v.parent.is_some() {
        d.field("Consume with", format!("-v {}:/path/in/container", v.name));
    }
    d.print();
}

/// The machine view of a volume (`inspect -o json`).
///
/// `cli-stability.md` publishes «the JSON output of `inspect`» as a stable
/// contract — fields may be ADDED, never removed nor retyped. Of the five
/// `inspect` commands only `container` actually emitted JSON; this one printed
/// aligned text, so the promise did not hold where an operator would go looking
/// for it. The text stays the default (changing it would break every script
/// reading it today); `-o json` is the machine path.
///
/// `usage_bytes` is `Option` and that is the whole point: a subtree this
/// process cannot read (the NORMAL case for a rootless volume owned by a mapped
/// subuid) must never serialize as `0`. Zero reads as "empty volume" and is
/// exactly how a full disk went unnoticed here before. `null` means UNKNOWN,
/// and `usage_unreadable_dirs` says how much was skipped.
#[derive(serde::Serialize)]
struct VolumeInspect<'a> {
    name: &'a str,
    driver: &'a str,
    mountpoint: &'a str,
    created_unix: u64,
    usage_bytes: Option<u64>,
    usage_unreadable_dirs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_bytes: Option<u64>,
    // Only ever set for a network-backed volume (the former `kind: Storage`) —
    // `storage inspect -o json` used to be the only place these showed up in
    // machine-readable form. Added here (never removed, per `cli-stability.md`)
    // so cutting that command loses no JSON field a script might already read.
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<&'a str>,
}

fn cmd_inspect(store: &VolumeStore, name: &str, format: output::OutputFormat) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    let v = store.inspect(name)?;
    let usage = measured_usage(std::path::Path::new(&v.mountpoint));
    if format == output::OutputFormat::Json {
        return output::print_json(&[VolumeInspect {
            name: &v.name,
            driver: &v.driver,
            mountpoint: &v.mountpoint,
            created_unix: v.created_unix,
            usage_bytes: usage.is_complete().then_some(usage.bytes),
            usage_unreadable_dirs: usage.unreadable,
            quota_bytes: v.quota_bytes,
            device: v.device.as_deref(),
            options: v.options.as_deref(),
        }]);
    }
    println!("{:<13}{}", format!("{}:", super::po::t("name")), v.name);
    println!("{:<13}{}", format!("{}:", super::po::t("driver")), v.driver);
    println!(
        "{:<13}{}",
        format!("{}:", super::po::t("mountpoint")),
        v.mountpoint
    );
    // Only ever set for a network-backed volume (the former `kind: Storage`) —
    // omitted for a plain volume rather than printed empty, same as `quota`
    // below. This is the text-mode half of what used to be `storage inspect`
    // (B5 CLI collapse): the machine half already showed these in `-o json`.
    if let Some(device) = v.device.as_deref() {
        println!("{:<13}{device}", format!("{}:", super::po::t("device")));
    }
    if let Some(options) = v.options.as_deref() {
        println!("{:<13}{options}", format!("{}:", super::po::t("options")));
    }
    println!(
        "{}",
        super::po::tf(
            "created:     unix={ts}",
            &[("ts", &v.created_unix.to_string())],
        )
    );
    // An unreadable subtree must never print as `0 bytes` — that reads as an
    // empty volume and is exactly how a full disk went unnoticed.
    if usage.is_complete() {
        println!(
            "{:<13}{} bytes",
            format!("{}:", super::po::t("usage")),
            usage.bytes
        );
    } else {
        println!(
            "{:<13}{}",
            format!("{}:", super::po::t("usage")),
            fmt_measured(usage, None)
        );
    }
    if let Some(q) = v.quota_bytes {
        println!("{:<13}{q} bytes", format!("{}:", super::po::t("quota")));
    }
    Ok(())
}

/// Default snapshot name: UTC timestamp `YYYYMMDD-HHMMSS` (no `chrono` — the
/// runtime does not bring it in; uses `libc::gmtime_r`).
fn default_snap_name() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as libc::time_t;
    // SAFETY: `libc::tm` is a plain C struct of integers (and one pointer, which may be null);
    // all-zero bytes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is valid; `gmtime_r` writes into `tm` (our buffer).
    unsafe { libc::gmtime_r(&t, &mut tm) };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Runs a snapshot operation via the right path: rootless → re-exec
/// `__volsnap` in a mapped userns (owner of the subuids); rootful/no-helpers →
/// direct. The `__volsnap` handler lives in `cmd::mapped` (see the note there on
/// the re-exec contract that the public engine was missing).
/// Measured usage of a tree, falling back to the MAPPED userns when the direct
/// walk could not read everything.
///
/// This is the CLI half of the `Usage`/`__duusage` fix. The direct walk is tried
/// first because it is free and correct for the majority of volumes; only when it
/// reports unreadable subtrees (the rootless subuid case — every managed database)
/// do we pay for a `reexec_mapped`, where we own the subuids and see the real size.
/// If even that is unavailable (no subid helpers, no rootless), the caller gets
/// the incomplete `Usage` back and must render it as UNKNOWN — never as 0, which
/// is the bug this whole path exists to kill.
pub(crate) fn measured_usage(path: &std::path::Path) -> delonix_volume::Usage {
    let direct = delonix_volume::measure(path);
    if direct.is_complete() {
        return direct;
    }
    let out = std::env::temp_dir().join(format!("delonix-duusage-{}", std::process::id()));
    let _ = std::fs::remove_file(&out);
    let p = path.to_string_lossy().to_string();
    let o = out.to_string_lossy().to_string();
    let mapped = match delonix_linux::reexec_mapped(&["__duusage", &p, &o]) {
        Some(true) => std::fs::read_to_string(&out)
            .ok()
            .and_then(|s| parse_duusage(&s)),
        // `Some(false)` = the mapped child failed; `None` = no rootless/subid
        // helpers at all. Either way we cannot improve on `direct`.
        _ => None,
    };
    let _ = std::fs::remove_file(&out);
    mapped.unwrap_or(direct)
}

/// Parses the `<bytes> <unreadable>` line `__duusage` writes.
///
/// **PURE**, and strict on purpose: a line it cannot fully understand yields
/// `None`, so the caller keeps the direct (incomplete) measurement instead of
/// inventing a complete one. Being lenient here — taking the byte count and
/// assuming zero unreadable — is precisely how an incomplete walk came to report
/// itself as authoritative.
fn parse_duusage(s: &str) -> Option<delonix_volume::Usage> {
    let mut it = s.split_whitespace();
    let bytes = it.next()?.parse::<u64>().ok()?;
    let unreadable = it.next()?.parse::<u64>().ok()?;
    Some(delonix_volume::Usage { bytes, unreadable })
}

/// Renders a measured usage for humans, with the quota denominator when there is
/// one. An INCOMPLETE measurement is labelled as such instead of printing a
/// number that reads as authoritative.
pub(crate) fn fmt_measured(u: delonix_volume::Usage, quota: Option<u64>) -> String {
    if !u.is_complete() {
        return super::po::tf(
            "unknown (>= {seen}, {n} dir(s) unreadable — run as the data's owner)",
            &[
                ("seen", &output::fmt_size(u.bytes)),
                ("n", &u.unreadable.to_string()),
            ],
        );
    }
    fmt_usage(u.bytes, quota)
}

pub(crate) fn volsnap_run(
    mode: &str,
    data: &std::path::Path,
    tarball: &std::path::Path,
) -> Result<()> {
    let d = data.to_string_lossy().to_string();
    let t = tarball.to_string_lossy().to_string();
    match delonix_linux::reexec_mapped(&["__volsnap", mode, &d, &t]) {
        Some(true) => Ok(()),
        Some(false) => Err(Error::Runtime {
            context: "volume snapshot",
            message: super::po::tf(
                "__volsnap {mode} failed in the mapped userns (see /etc/subuid)",
                &[("mode", mode)],
            ),
        }),
        // No rootless/helpers: run direct (already owner of the files).
        None => super::mapped::volsnap(mode, data, tarball),
    }
}

fn cmd_snapshot(store: &VolumeStore, action: SnapshotCmd) -> Result<()> {
    match action {
        SnapshotCmd::Create { volume, name } => {
            let snap = name.unwrap_or_else(default_snap_name);
            let tarball = store.snapshot_path(&volume, &snap)?;
            if tarball.exists() {
                return Err(Error::Conflict(super::po::tf(
                    "snapshot '{snap}' already exists",
                    &[("snap", &snap)],
                )));
            }
            // ONE implementation of the pack, shared with `kind: Snapshot` — the
            // mapped-userns re-exec is injected (see `VolumeStore::create_snapshot`).
            store.create_snapshot(&volume, &snap, &|data, tb| volsnap_run("create", data, tb))?;
            let size = std::fs::metadata(&tarball).map(|m| m.len()).unwrap_or(0);
            println!(
                "{}",
                super::po::tf(
                    "snapshot '{snap}' of volume '{volume}' created ({size})",
                    &[
                        ("snap", &snap),
                        ("volume", &volume),
                        ("size", &super::output::fmt_size(size))
                    ],
                )
            );
            println!(
                "{}",
                super::output::dim(super::po::t(
                    "(crash-consistent: for DB consistency, stop/dump the consumer first)"
                ))
            );
        }
        SnapshotCmd::Ls { volume } => {
            // No argument: snapshots of ALL volumes, with a VOLUME column.
            let vols: Vec<String> = match volume {
                Some(v) => {
                    store.inspect(&v)?; // validates that the volume exists
                    vec![v]
                }
                None => store.list()?.into_iter().map(|v| v.name).collect(),
            };
            let mut t = super::output::Table::new(&["VOLUME", "SNAPSHOT", "SIZE", "CREATED"])
                .right_align(2);
            for v in vols {
                for (n, size, ts) in store.list_snapshots(&v)? {
                    t.row(vec![
                        v.clone(),
                        n,
                        super::output::fmt_size(size),
                        super::output::fmt_local(ts.max(0) as u64),
                    ]);
                }
            }
            t.print();
        }
        SnapshotCmd::Restore { volume, snap } => {
            let v = store.inspect(&volume)?;
            let tarball = store.snapshot_path(&volume, &snap)?;
            if !tarball.exists() {
                // `of volume` and not `do volume`: this string is fed to
                // `NotFound`'s English Display (`no such {0}`), and the result
                // came out half-translated — `no such snapshot x do volume y`.
                return Err(Error::NotFound(format!(
                    "snapshot '{snap}' of volume '{volume}'"
                )));
            }
            super::output::warn(&super::po::tf(
                "restoring '{volume}' from '{snap}' — stop the volume's consumers first",
                &[("volume", &volume), ("snap", &snap)],
            ));
            volsnap_run("restore", std::path::Path::new(&v.mountpoint), &tarball)?;
            println!(
                "{}",
                super::po::tf(
                    "volume '{volume}' restored from snapshot '{snap}'",
                    &[("volume", &volume), ("snap", &snap)],
                )
            );
        }
        SnapshotCmd::Rm { volume, snap } => {
            store.remove_snapshot(&volume, &snap)?;
            println!(
                "{}",
                super::po::tf(
                    "snapshot '{snap}' of volume '{volume}' deleted",
                    &[("snap", &snap), ("volume", &volume)],
                )
            );
        }
    }
    Ok(())
}

/// What would break if this volume disappeared right now: containers whose
/// record still mounts it, and `kind: ShareVolume` slices carved out of it.
///
/// Both halves come from state that is already persisted — `c.mounts` (which
/// exists precisely so a `start` can rebuild the same mounts) and the volume
/// records themselves — so there is no new bookkeeping to keep in sync.
pub(crate) struct VolumeRefs {
    /// `name (running)` / `name (stopped)` per referencing container.
    pub containers: Vec<String>,
    /// The shares whose data lives INSIDE this volume, spelled the way the
    /// planner already spells them: `<namespace>/<name>` for a scoped one, the
    /// bare name for a share carved out with no owner. An operator told only
    /// `db` cannot find which tenant to talk to when two of them have one.
    pub shares: Vec<String>,
    /// `name (state)` per VM whose 9p share (`spec.volumes`) is this volume.
    /// The guard looked only at containers, so `volume rm`/`volume prune`
    /// deleted the data a running guest was using (2026-12-02 production
    /// review, H15).
    pub vms: Vec<String>,
    /// Why a reference could NOT be checked. Non-empty means "assume in use":
    /// an unreadable store used to read as "nobody uses it", and the volume
    /// went.
    pub unknown: Vec<String>,
}

impl VolumeRefs {
    pub fn is_empty(&self) -> bool {
        self.containers.is_empty()
            && self.shares.is_empty()
            && self.vms.is_empty()
            && self.unknown.is_empty()
    }

    /// Used by a WORKLOAD (container or VM), or not known not to be — what a
    /// sweep must never take. Shares are left out: see `prune::classify_volumes`.
    pub fn in_use_by_workload(&self) -> bool {
        !self.containers.is_empty() || !self.vms.is_empty() || !self.unknown.is_empty()
    }
}

/// Collects every live reference to `name`. Matching is by RESOLVED mountpoint,
/// not by the `-v` spec string: the record stores the source path, and a bind of
/// the same path must count just as much as a named reference.
pub(crate) fn volume_refs(store: &VolumeStore, name: &str) -> VolumeRefs {
    let mut out = VolumeRefs {
        containers: Vec::new(),
        shares: Vec::new(),
        vms: Vec::new(),
        unknown: Vec::new(),
    };
    let Ok(vol) = store.inspect(name) else {
        return out;
    };
    let mount = std::path::Path::new(&vol.mountpoint);

    let containers = super::util::open_stores().and_then(|(_, cstore)| {
        let bad = cstore.unreadable();
        if bad.is_empty() {
            cstore.list().map_err(Into::into)
        } else {
            Err(Error::Invalid(format!(
                "{} unreadable container record(s)",
                bad.len()
            )))
        }
    });
    match containers {
        Err(e) => out.unknown.push(format!("containers: {e}")),
        Ok(list) => {
            for c in list {
                let uses = c.mounts.iter().any(|m| {
                    let src = std::path::Path::new(&m.source);
                    src == mount || src.starts_with(mount)
                });
                if !uses {
                    continue;
                }
                let alive = c.is_live();
                let state = if alive {
                    super::po::t("running")
                } else {
                    super::po::t("stopped")
                };
                out.containers.push(format!("{} ({state})", c.name));
            }
        }
    }
    let base = state_root();
    match delonix_vm::records(&base) {
        Err(e) => out.unknown.push(format!("VMs: {e}")),
        Ok(_) if !delonix_vm::unreadable_records(&base).is_empty() => {
            out.unknown.push("VMs: unreadable VM record(s)".into())
        }
        Ok(vms) => out.vms = vms_using(&vms, mount),
    }

    // A share is a real subdirectory of its parent volume, registered as its own
    // volume record — so "is a share of this" is exactly "my mountpoint lives
    // under yours".
    //
    // BUG FIXED HERE (measured live on v3.0.0): the walk used `store.list()`,
    // which by design reads only the direct children of the store root and so
    // CANNOT see `volumes/.ns/<ns>/` — every share deliberately scoped to a
    // tenant was invisible to the guard, and `volume rm <parent>` succeeded with
    // no `--force` and no refusal, leaving the tenant's record pointing into a
    // deleted tree. `list_all` is the call that spans the sub-trees, and its own
    // doc comment names this failure class; `volume ls -A` has used it all along
    // for exactly this reason.
    //
    // The walk starts from the UNSCOPED root, never from `store`: `cmd_rm_with`
    // hands us a store already rooted at `.ns/<ns>` when `-n` is given, and
    // `list_all` on that one would look for `.ns` under `.ns/<ns>/` and find
    // nothing — the same blindness one directory deeper. The lookup of `name`
    // above stays on the caller's store, which is what makes a scoped `rm`
    // resolve its own volume.
    if let Ok(root) = VolumeStore::open(state_root()) {
        if let Ok(all) = root.list_all() {
            for owned in all {
                // Self is excluded by MOUNTPOINT, not by name. Once the walk
                // spans namespaces the name stops being unique — two tenants
                // both call it `db` — and `v.name == vol.name` would read one
                // tenant's share as "myself" and drop it from the guard. The
                // path is what is unique on disk, and comparing it excludes self
                // exactly, since `starts_with` is true for equal paths.
                if owned.volume.mountpoint == vol.mountpoint {
                    continue;
                }
                if std::path::Path::new(&owned.volume.mountpoint).starts_with(mount) {
                    out.shares.push(match &owned.namespace {
                        Some(ns) => scoped_plan_name(ns, &owned.volume.name),
                        None => owned.volume.name.clone(),
                    });
                }
            }
        }
    }
    out
}

/// `name (state)` of every VM whose 9p share (`spec.volumes`) is the volume
/// mounted at `mount` or a directory inside it. Pure, so the match is tested
/// without a VM.
fn vms_using(vms: &[delonix_compute::Vm], mount: &std::path::Path) -> Vec<String> {
    vms.iter()
        .filter(|vm| {
            vm.boot.volumes.iter().any(|v| {
                let src = std::path::Path::new(&v.source);
                src == mount || src.starts_with(mount)
            })
        })
        .map(|vm| format!("{} ({})", vm.name, vm.status))
        .collect()
}

/// `volume prune` — destroys every LOCAL volume nothing references.
///
/// This is the most dangerous of the four prunes and the only one `system
/// prune` deliberately does not include (nor does `docker system prune`):
/// everything else here reclaims derived state that can be rebuilt, and this
/// deletes the one thing that cannot.
///
/// So the decision is made by `prune::classify_volumes`, which is PURE and
/// tested as data, and the four exclusions it applies are not caution in
/// general — three of them are paths this engine has already been burned by:
/// destroying a live container's data, destroying a parent `Storage` out from
/// under every `kind: ShareVolume` carved into it, and orphaning a remote
/// dataset by deleting the only record that pointed at it. The fourth (network
/// drivers) is declared infrastructure, not debris.
///
/// A kept volume that LOOKS prunable prints why. A prune that quietly does
/// nothing is the failure this repo calls dishonest reporting.
fn cmd_prune(
    store: &VolumeStore,
    force: bool,
    namespace: Option<String>,
    all_namespaces: bool,
    dry_run: bool,
) -> Result<()> {
    let owners = super::prune::volume_owners(store)?;
    let scope = match (namespace, all_namespaces) {
        (Some(ns), _) => {
            // A filter that matches nothing is REFUSED, never run as an empty
            // sweep that reports success. This is the reaper rule the nightly
            // gate learned the expensive way: the wrong filter is the problem,
            // not the solution, and "0 removed" from a typo is
            // indistinguishable from "0 removed, nothing to do".
            if !owners.contains(&ns) {
                return Err(Error::NotFound(super::po::tf(
                    "volume owned by namespace '{ns}' — owners that do own volumes: {list}",
                    &[
                        ("ns", &ns),
                        (
                            "list",
                            // A whole phrase, never a loose "none": a bare word
                            // shared as a `msgid` across contexts is how one of
                            // the two translations silently comes out with the
                            // wrong gender.
                            &if owners.is_empty() {
                                super::po::t("none — no namespace owns a volume here").to_string()
                            } else {
                                owners.join(", ")
                            },
                        ),
                    ],
                )));
            }
            super::prune::Scope::Namespace(ns)
        }
        (None, true) => super::prune::Scope::Everything,
        (None, false) => super::prune::Scope::Unowned,
    };

    let facts = super::prune::volume_facts(store, &scope)?;
    let (take, keep) = super::prune::classify_volumes(&facts);

    for (v, why) in &keep {
        if let Some(reason) = super::prune::keep_reason(why) {
            println!(
                "{}",
                super::po::tf(
                    "kept {name}: {reason}",
                    &[("name", &v.qualified()), ("reason", &reason)]
                )
            );
        }
    }
    if take.is_empty() {
        println!("{}", super::po::t("no unreferenced volume to remove"));
        note_unswept_owners(&scope, &owners);
        return Ok(());
    }

    let names: Vec<String> = take.iter().map(|v| v.qualified()).collect();
    if dry_run {
        let n = names.len().to_string();
        let head = super::po::tf("dry run — would DESTROY {n} volume(s)", &[("n", &n)]);
        println!("{}", super::prune::listed(&head, &names));
        note_unswept_owners(&scope, &owners);
        return Ok(());
    }
    if !super::prune::confirm(
        force,
        super::po::t(
            "`volume prune` DESTROYS the data of every unreferenced volume — pass --force to \
             confirm when not on a terminal",
        ),
        Some(super::prune::listed(
            &super::prune::by_count(
                take.len(),
                super::po::t("1 volume will be DESTROYED, data included:"),
                super::po::tf(
                    "{n} volumes will be DESTROYED, data included:",
                    &[("n", &take.len().to_string())],
                ),
            ),
            &names,
        )),
        super::po::t("The data cannot be recovered afterwards. Continue? [y/N]"),
    )? {
        return Ok(());
    }

    let swept = super::prune::sweep_volumes(store, &take);
    let mut tally = super::output::Tally::done();
    tally.add(super::po::t("volumes"), swept.removed.len() as u64);
    super::prune::print_freed(&tally, Some(swept.freed));
    note_unswept_owners(&scope, &owners);
    Ok(())
}

/// Says out loud which owners the sweep did NOT look at.
///
/// The default scope stays the unscoped root on purpose — widening the blast
/// radius of a command that destroys data, for everyone who already runs it
/// unattended with `--force`, is not a bug fix. But staying narrow AND quiet is
/// how a tenant's volumes outlive every prune ever run: the operator reads
/// "no unreferenced volume to remove" as "the store is clean". So the scope
/// stays, and the silence goes.
fn note_unswept_owners(scope: &super::prune::Scope, owners: &[String]) {
    if !matches!(scope, super::prune::Scope::Unowned) || owners.is_empty() {
        return;
    }
    println!(
        "{}",
        super::po::tf(
            "not considered: {n} namespace(s) own volumes ({list}) — use --namespace <ns> or \
             --all-namespaces",
            &[
                ("n", &owners.len().to_string()),
                ("list", &owners.join(", ")),
            ]
        )
    );
}

/// Removes a volume.
///
/// **Two confirmed data-loss paths are closed here.** Before this, `cmd_rm` was
/// a bare `store.remove(name)`:
/// - it happily destroyed a volume bind-mounted into a **running** container
///   (measured: a live container's `/data` went from 30 MiB to empty, exit 0,
///   no warning) — Docker refuses this outright;
/// - and it destroyed a parent `Storage` out from under every
///   `kind: ShareVolume` carved into it, leaving the share records pointing at a
///   deleted path while `sharevolume ls` still reported them healthy at
///   `USED 0 B` — silent, total, multi-tenant data loss from one command.
///
/// So the reference check is the default and `--force` is the explicit override,
/// which is also what makes the operation predictable for any caller:
/// a plain `rm` can never take someone's live data with it.
///
/// It also passes `remove_tree_mapped` down as the tree remover: in rootless the
/// data belongs to a SUBUID, and without the hook the removal failed with a bare
/// `Permission denied` and the volume could not be deleted by ANY command.
/// The record `volume rm` would remove, looked up in the same (optionally
/// namespaced) store `cmd_rm_with` uses. Lets `volume rm -f` of an absent
/// name exit 0 (see `container::rm_force_skips`).
fn volume_lookup(store: &VolumeStore, name: &str, namespace: Option<&str>) -> Result<()> {
    match namespace {
        Some(ns) => {
            VolumeStore::open_scoped(state_root(), ns)?.inspect(name)?;
        }
        None => {
            store.inspect(name)?;
        }
    }
    Ok(())
}

pub(crate) fn cmd_rm(store: &VolumeStore, name: &str, force: bool) -> Result<()> {
    cmd_rm_with(store, name, force, false, false, None)
}

/// `cmd_rm`, plus the option to destroy the storage this volume was
/// PROVISIONED with on a remote NAS, the option to purge a SHARE's own data,
/// and an optional namespace to scope the lookup to.
///
/// `destroy_remote` defaults to false everywhere and always will: removing a
/// volume is a local operation, and taking someone's dataset down with it is
/// not something to infer. ADR-0009 puts it behind its own flag for the same
/// reason `--purge-data` exists for a share.
pub(crate) fn cmd_rm_with(
    store: &VolumeStore,
    name: &str,
    force: bool,
    destroy_remote: bool,
    purge_data: bool,
    namespace: Option<&str>,
) -> Result<()> {
    let scoped;
    let store = match namespace {
        Some(ns) => {
            scoped = VolumeStore::open_scoped(state_root(), ns)?;
            &scoped
        }
        None => store,
    };
    // `inspect` first: a volume with no record at all is a plain NotFound, and
    // must stay one (`rm` of something absent is an error, docker parity).
    let vol = store.inspect(name)?;
    // A share does not own a mount of its own — `--purge-data` is the only
    // way its data goes, and asking for it on a volume that is NOT a share is
    // a no-op dressed as a real flag: that volume's own removal below already
    // takes its data with it. Refuse rather than silently ignore.
    if purge_data && vol.parent.is_none() {
        return Err(Error::Invalid(super::po::tf(
            "'{name}' is not a share (no --parent) — its own removal already deletes its data; \
             --purge-data has nothing to do here",
            &[("name", name)],
        )));
    }
    if !force {
        let refs = volume_refs(store, name);
        if !refs.is_empty() {
            let mut who: Vec<String> = Vec::new();
            if !refs.containers.is_empty() {
                who.push(super::po::tf(
                    "container(s): {list}",
                    &[("list", &refs.containers.join(", "))],
                ));
            }
            if !refs.shares.is_empty() {
                who.push(super::po::tf(
                    "share volume(s): {list}",
                    &[("list", &refs.shares.join(", "))],
                ));
            }
            if !refs.vms.is_empty() {
                who.push(super::po::tf(
                    "VM(s): {list}",
                    &[("list", &refs.vms.join(", "))],
                ));
            }
            if !refs.unknown.is_empty() {
                who.push(super::po::tf(
                    "something that could not be checked ({list})",
                    &[("list", &refs.unknown.join("; "))],
                ));
            }
            return Err(Error::Invalid(super::po::tf(
                "volume '{name}' is in use by {who} — stop/remove them first, or pass --force to \
                 destroy the data anyway",
                &[("name", name), ("who", &who.join("; "))],
            )));
        }
    }
    // The remote goes FIRST, and the local record LAST. The record is the only
    // thing that says WHICH dataset on WHICH appliance belongs to this volume;
    // deleting it first and then failing to reach the NAS would leave a dataset
    // orphaned with nothing left anywhere pointing at it. Same rule the v0.37.0
    // audit wrote down after `volume rm` deleted the bookkeeping ahead of the
    // data: destroy in order, and take the accounting down last.
    if destroy_remote {
        let what = super::provision::destroy_remote(&vol.annotations)?;
        println!(
            "volume/{name}: {} {what}",
            super::po::t("destroyed the provisioned storage"),
        );
    }
    // A volume in a storage pool: its data goes back through the pool's driver,
    // which deletes only what carries this engine's stamp. BEFORE the record,
    // for the same reason as the remote above — the record is what says which
    // pool holds it, and a release that fails leaves the volume fully visible.
    super::storage_pool::release_volume(&vol, namespace)?;
    store.remove_with(name, Some(&delonix_linux::remove_tree_mapped))?;
    // A network-storage volume's NAS username+password live in a sidecar file
    // this store never touches (see `storage::remove_credentials`) — a plain
    // volume never had one, so this is a harmless no-op for it. Unconditional
    // so the generic `delete volume`/`volume rm` path (this function) can no
    // longer leave a credential behind the way `store.remove(name)` alone did
    // before the B5 CLI collapse folded `storage rm` into this one.
    super::storage::remove_credentials(name);
    // `remove_with` never touches `vol.mountpoint` for a share (it lives
    // outside this store's own `dir(name)` — see its doc comment), so the
    // purge is a SEPARATE step here, after the record is already gone. That
    // ordering is safe (unlike a plain volume's data-then-bookkeeping rule)
    // precisely because the two paths never overlap: the record removed
    // above is this store's own bookkeeping directory, never the shared data.
    if purge_data {
        // NEVER claim a deletion that did not happen (B5 CLI collapse: the
        // `sharevolume rm --purge-data` invariant this folds in). In
        // rootless a tenant's share is written by a container in a mapped
        // userns, so a plain `remove_dir_all` may hit EACCES — the mapped
        // fallback is what `volumes rm` already uses for the same reason.
        if std::fs::remove_dir_all(&vol.mountpoint).is_err() {
            delonix_linux::remove_tree_mapped(std::path::Path::new(&vol.mountpoint));
        }
        if std::path::Path::new(&vol.mountpoint).exists() {
            return Err(Error::Runtime {
                context: "volume purge",
                message: super::po::tf(
                    "the data of '{name}' at {path} could NOT be deleted — the volume record was \
                     already removed, so it is not lost track of; delete it as the data's owner",
                    &[("name", name), ("path", &vol.mountpoint)],
                ),
            });
        }
    }
    let label = VolumeId::new(namespace, &vol.name).to_string();
    delonix_node::events::emit(
        &state_root(),
        "volume",
        "remove",
        &label,
        &label,
        if force { Some("force") } else { None },
    );
    println!(
        "{name}{}",
        if purge_data {
            format!(" ({})", super::po::t("data deleted"))
        } else {
            String::new()
        }
    );
    Ok(())
}

/// `volume export` — packs the volume's data directory into an uncompressed tar
/// (`podman volume export`), to a file (`-o`) or stdout.
///
/// The tar is of the directory CONTENTS (entries rooted at `.`), so it imports
/// back cleanly with `volume import`. Refuses to spew a binary tar onto a
/// terminal, exactly as `container export` does.
///
/// Packed in the mapped userns, as a snapshot is: a file of a database belongs
/// to a subordinate id this process cannot read (#1794). It goes to a temporary
/// file first, so a failure leaves neither half an archive on disk nor in the pipe.
fn cmd_export(store: &VolumeStore, name: &str, output: Option<&std::path::Path>) -> Result<()> {
    let v = store.inspect(name)?;
    if output.is_none() && std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        // Refuse to write a binary tar onto a terminal, as Docker/Podman do.
        return Err(Error::Invalid(
            "refusing to write a tar archive to a terminal — redirect stdout or use `-o <PATH>`"
                .into(),
        ));
    }
    let shown = output.unwrap_or(std::path::Path::new("-")).display();
    let fail = |e: std::io::Error| Error::Invalid(format!("writing {shown}: {e}"));
    let dir = match output {
        Some(p) => match p.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        },
        None => std::env::temp_dir(),
    };
    // The re-exec keeps no promise about its working directory.
    let dir = std::fs::canonicalize(dir).map_err(fail)?;
    let tmp = super::kindmode::RemoveOnDrop(
        dir.join(format!(".delonix-export-{}.tar", std::process::id())),
    );
    volsnap_run("export", std::path::Path::new(&v.mountpoint), &tmp.0)?;
    match output {
        Some(path) => {
            std::fs::rename(&tmp.0, path).map_err(fail)?;
            eprintln!("exported volume {name} to {}", path.display());
        }
        None => {
            let mut f = std::fs::File::open(&tmp.0).map_err(fail)?;
            std::io::copy(&mut f, &mut std::io::stdout()).map_err(fail)?;
        }
    }
    Ok(())
}

/// `volume import` — extracts a tar INTO an already-existing volume's data
/// directory (`podman volume import`).
///
/// The volume must exist first (`inspect` fails otherwise, matching Podman,
/// which does not create it). A plain OR a gzip tar is accepted, so a
/// `volume export | gzip` round-trips.
fn cmd_import(store: &VolumeStore, name: &str, file: &std::path::Path) -> Result<()> {
    let v = store.inspect(name)?;
    let from = std::fs::canonicalize(file)
        .map_err(|e| Error::Invalid(format!("reading {}: {e}", file.display())))?;
    volsnap_run("import", std::path::Path::new(&v.mountpoint), &from)?;
    eprintln!("imported {} into volume {name}", file.display());
    Ok(())
}

/// `volume mount` — Podman's quiet mountpoint probe: prints the host path of the
/// volume's data directory and nothing else, so a script can `cd "$(delonix
/// volume mount v)"`. The path is the same `mountpoint` that `inspect` reports.
fn cmd_mount(store: &VolumeStore, name: &str) -> Result<()> {
    let v = store.inspect(name)?;
    println!("{}", v.mountpoint);
    Ok(())
}

/// `volume unmount` (alias `umount`) — the counterpart of `mount`. A Delonix
/// volume is a plain host directory, so there is nothing to actively unmount:
/// this only validates that the volume exists, prints nothing and exits 0. It
/// exists for parity with `podman volume unmount`, whose own job (dropping a
/// fuse-overlayfs mount) has no equivalent here.
fn cmd_unmount(store: &VolumeStore, name: &str) -> Result<()> {
    store.inspect(name)?;
    Ok(())
}

/// `volume exists` — Podman's quiet existence probe: nothing on stdout, exit 0
/// when the volume is there and exit 1 when it is not.
///
/// It goes through the SAME `VolumeStore::inspect` that `rm`/`inspect` use, so
/// "exists" means exactly what those two mean by it. The exit is 1 (not the 4
/// a bare `NotFound` would map to) and silent on purpose: Podman's `exists` is
/// a plain yes/no in `$?`, with no message on either path — returning the
/// error variant would both print a line and classify it as `NOT_FOUND`.
fn cmd_exists(store: &VolumeStore, name: &str) -> Result<()> {
    if store.inspect(name).is_err() {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// H15: a VM that shares a volume (or a directory inside it) over 9p is a
    /// reference; one that shares something else is not.
    #[test]
    fn a_vm_sharing_the_volume_is_a_reference() {
        let vm = |name: &str, src: &str| {
            let mut v = delonix_compute::Vm::new(
                name.into(),
                "/d.qcow2".into(),
                "/o.qcow2".into(),
                1,
                "1G".into(),
                "ingress".into(),
                String::new(),
                String::new(),
                String::new(),
            );
            v.boot.volumes.push(delonix_compute::VmVolume {
                tag: "data".into(),
                source: src.into(),
                mount_path: "/mnt".into(),
                read_only: false,
            });
            v
        };
        let mount = std::path::Path::new("/s/volumes/db/_data");
        let vms = [
            vm("a", "/s/volumes/db/_data"),
            vm("b", "/s/volumes/db/_data/sub"),
            vm("c", "/s/volumes/other/_data"),
        ];
        let got = super::vms_using(&vms, mount);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(
            got[0].starts_with("a ") && got[1].starts_with("b "),
            "{got:?}"
        );
    }

    use super::{fmt_size_cell, fmt_usage, parse_duusage, VolumeSpec};

    /// `SHARE_BLOCK_FIELDS` is `ShareBlock`'s fields plus the `storageRef`
    /// alias, which the schema does not list. Add a field to the struct and
    /// this fails until the const names it.
    #[test]
    fn share_block_fields_cover_exactly_the_struct() {
        let from_struct = crate::cmd::manifest::schema_field_names::<super::ShareBlock>();
        let mut from_const: Vec<String> = super::SHARE_BLOCK_FIELDS
            .iter()
            .filter(|f| **f != "storageRef")
            .map(|s| s.to_string())
            .collect();
        from_const.sort();
        assert_eq!(
            from_struct, from_const,
            "SHARE_BLOCK_FIELDS diverged from ShareBlock"
        );
    }

    /// The mapped walk sees far more than the direct one — root in the userns
    /// even reads a `chmod 000` directory owned by a mapped uid — but it does not
    /// see EVERYTHING: a subtree outside the mapping still comes back
    /// incomplete. Dropping the unreadable count on the way back made such a
    /// measurement assert it was complete, which is the bug `Usage` exists to
    /// prevent.
    #[test]
    fn duusage_brings_back_incompleteness_not_just_the_bytes() {
        let u = parse_duusage("4096 2\n").expect("valid line");
        assert_eq!(u.bytes, 4096);
        assert_eq!(u.unreadable, 2);
        assert!(
            !u.is_complete(),
            "2 unread dirs is not a complete measurement"
        );

        let ok = parse_duusage("120\u{20}0").expect("valid line");
        assert!(ok.is_complete());

        // Strict: anything it cannot fully parse keeps the caller on the direct
        // measurement instead of fabricating a complete one.
        assert!(
            parse_duusage("4096").is_none(),
            "without the 2nd field, refuse"
        );
        assert!(parse_duusage("").is_none());
        assert!(parse_duusage("abc def").is_none());
    }

    #[test]
    fn volumespec_accepts_legacy_options_and_canonical_mountoptions() {
        let legacy: VolumeSpec = serde_yaml::from_str("driver: nfs\noptions: vers=4,ro\n").unwrap();
        assert_eq!(legacy.options.as_deref(), Some("vers=4,ro"));
        let canon: VolumeSpec =
            serde_yaml::from_str("driver: nfs\nmountOptions: vers=4,ro\n").unwrap();
        assert_eq!(canon.options.as_deref(), Some("vers=4,ro"));
    }

    #[test]
    fn usage_without_quota_shows_only_usage() {
        assert_eq!(fmt_usage(1536, None), "1.5 KiB");
    }

    #[test]
    fn usage_with_quota_shows_percentage() {
        assert_eq!(
            fmt_usage(512 * 1024 * 1024, Some(1024 * 1024 * 1024)),
            "512.0 MiB / 1.00 GiB (50%)"
        );
    }

    #[test]
    fn usage_with_quota_zero_does_not_divide_by_zero() {
        // A quota of 0 would give `inf%`/NaN in the percentage — degrades to raw usage.
        assert_eq!(fmt_usage(100, Some(0)), "100 B / 0 B");
    }

    /// The documented field list and the code that builds it are two places
    /// saying the same thing, and this repo has already paid three times for
    /// letting two such places drift (the docs described `serve docker-api` as
    /// read-only, `cluster kubeadm` without HA, `network` without a realized
    /// overlay). This test is the constant's real consumer: it fails the moment
    /// a field is compared without being documented.
    #[test]
    fn the_compared_fields_are_the_documented_ones() {
        // Two documents, because no single volume carries every comparable
        // field: `parent` belongs to a share, and a share has neither driver nor
        // device. Between them they have to cover the constant exactly.
        let net: super::VolumeSpec = serde_yaml::from_str(
            "driver: nfs\ndevice: nas:/export\nmountOptions: vers=4\nquota: 10G\nalertPct: 80\n",
        )
        .unwrap();
        let share: super::VolumeSpec =
            serde_yaml::from_str("share:\n  from: nas\nquota: 5G\nalertPct: 90\n").unwrap();
        // A volume in a storage pool (ADR-0067): `pool` is compared, `size`
        // travels as the quota.
        let pooled: super::VolumeSpec = serde_yaml::from_str("pool: fast\nsize: 1G\n").unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for spec in [&net, &share, &pooled] {
            let f = super::desired_volume_fields("dados", spec).unwrap();
            for k in f.keys() {
                assert!(
                    super::RECONCILED_VOLUME_FIELDS.contains(&k.as_str()),
                    "{k} is compared but undocumented"
                );
                seen.insert(k.clone());
            }
        }
        // `labels` is the one field that comes from the document's metadata
        // and not from its spec — through `desired`, like the others.
        let doc: crate::cmd::manifest::ManifestDoc = serde_yaml::from_str(
            "apiVersion: storage.delonix.io/v1alpha1\nkind: Volume\nmetadata: { name: dados, labels: { app: web } }\nspec: {}\n",
        )
        .unwrap();
        for k in super::desired(&doc).unwrap().fields.keys() {
            assert!(
                super::RECONCILED_VOLUME_FIELDS.contains(&k.as_str()),
                "{k} is compared but undocumented"
            );
            seen.insert(k.clone());
        }
        assert_eq!(
            seen.len(),
            super::RECONCILED_VOLUME_FIELDS.len(),
            "documented but never produced: {:?}",
            super::RECONCILED_VOLUME_FIELDS
                .iter()
                .filter(|k| !seen.contains(**k))
                .collect::<Vec<_>>()
        );
        // The manifest says `10G`, the record stores bytes — normalizing the
        // manifest side is what stops a quota from reading as changed forever.
        let f = super::desired_volume_fields("dados", &net).unwrap();
        assert_eq!(f.get("quota").unwrap(), "10737418240");
        // A share is identified by the volume it is carved out of, and the plan
        // has to see it: `share.from` is what a `Replace` hinges on.
        let f = super::desired_volume_fields("dados", &share).unwrap();
        assert_eq!(f.get("parent").unwrap(), "nas");
    }

    /// A `share:` beside anything that mounts is two volumes in one document.
    /// Honouring one of them silently is the failure this refuses.
    #[test]
    fn a_share_cannot_also_declare_a_mount() {
        for (yaml, expected) in [
            (
                "share:\n  from: nas\nnfs:\n  server: 10.0.0.1\n  share: /export\n",
                "nfs/cifs/webdav",
            ),
            ("share:\n  from: nas\ndevice: /dev/sdb1\n", "device"),
            ("share:\n  from: nas\ndriver: nfs\n", "driver"),
        ] {
            let spec: super::VolumeSpec = serde_yaml::from_str(yaml).unwrap();
            let e = spec
                .check_share_exclusivity()
                .expect_err("a share with a mount must be refused")
                .to_string();
            assert!(e.contains(expected), "{e}");
        }
        // And the normal case still passes, both ways.
        let share: super::VolumeSpec = serde_yaml::from_str("share:\n  from: nas\n").unwrap();
        assert!(share.check_share_exclusivity().is_ok());
        let plain: super::VolumeSpec =
            serde_yaml::from_str("nfs:\n  server: 10.0.0.1\n  share: /export\n").unwrap();
        assert!(plain.check_share_exclusivity().is_ok());
    }

    /// The `ls`-row rendering of a measured `Usage`: plain size when complete,
    /// `">= "`-prefixed when not — distinct from `fmt_measured`'s full prose
    /// sentence, which would not fit a table cell alongside four other columns.
    #[test]
    fn fmt_size_cell_marks_an_incomplete_measurement_as_a_lower_bound() {
        let complete = delonix_volume::Usage {
            bytes: 2048,
            unreadable: 0,
        };
        assert_eq!(fmt_size_cell(&complete), super::output::fmt_size(2048));

        let incomplete = delonix_volume::Usage {
            bytes: 2048,
            unreadable: 3,
        };
        let rendered = fmt_size_cell(&incomplete);
        assert!(rendered.starts_with(">= "), "{rendered}");
        assert!(
            rendered.contains(&super::output::fmt_size(2048)),
            "{rendered}"
        );
    }

    fn vspec(yaml: &str) -> super::VolumeSpec {
        serde_yaml::from_str(yaml).unwrap()
    }

    /// The values Kubernetes refuses are refused here, by field.
    #[test]
    fn access_modes_and_reclaim_policy_are_checked_like_kubernetes() {
        for ok in [
            "{}",
            "accessModes: [ReadWriteOnce, ReadOnlyMany]\nreclaimPolicy: Delete\n",
            "accessModes: [ReadWriteOncePod]\n",
        ] {
            assert!(vspec(ok).check_modes_and_reclaim("v").is_ok(), "{ok}");
        }
        for (bad, needle) in [
            ("accessModes: [ReadWrite]\n", "'ReadWrite'"),
            (
                "accessModes: [ReadWriteOncePod, ReadOnlyMany]\n",
                "ReadWriteOncePod",
            ),
            ("reclaimPolicy: Recycle\n", "'Recycle'"),
        ] {
            let e = vspec(bad)
                .check_modes_and_reclaim("v")
                .unwrap_err()
                .to_string();
            assert!(e.contains("Volume 'v'") && e.contains(needle), "{bad}: {e}");
        }
    }

    /// `Retain` is what a volume says when nothing is written, so a plan of a
    /// volume applied before the field existed (no label: `Retain`) is clean.
    #[test]
    fn reclaim_policy_is_compared_and_defaults_to_retain() {
        let f = super::desired_volume_fields("v", &vspec("{}")).unwrap();
        assert_eq!(f.get("reclaimPolicy").map(String::as_str), Some("Retain"));
        let f = super::desired_volume_fields("v", &vspec("reclaimPolicy: Delete\n")).unwrap();
        assert_eq!(f.get("reclaimPolicy").map(String::as_str), Some("Delete"));
    }

    fn manifest(yaml: &str) -> Vec<super::ManifestDoc> {
        super::super::manifest::load_str(yaml, "t").unwrap()
    }

    const RO: &str = "apiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: assets }\nspec: { accessModes: [ReadOnlyMany] }\n";
    const RWOP: &str = "apiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: db }\nspec: { accessModes: [ReadWriteOncePod] }\n";

    fn pod(name: &str, extra: &str, vol: &str, ro: bool) -> String {
        format!(
            "---\napiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: {{ name: {name} }}\n\
             spec:\n  {extra}volumes: [{{ name: d, persistentVolumeClaim: {{ claimName: {vol} }} }}]\n  \
             containers: [{{ image: nginx, volumeMounts: [{{ name: d, mountPath: /data, readOnly: {ro} }}] }}]\n"
        )
    }

    /// `ReadOnlyMany` refuses a read-write mount and names it; a read-only one
    /// passes.
    #[test]
    fn a_read_only_many_volume_refuses_a_writing_mount() {
        let issues = super::access_mode_issues(&manifest(&format!(
            "{RO}{}",
            pod("web", "", "assets", false)
        )));
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].contains("'assets'")
                && issues[0].contains("'web'")
                && issues[0].contains("/data"),
            "{issues:?}"
        );
        assert!(super::access_mode_issues(&manifest(&format!(
            "{RO}{}",
            pod("web", "", "assets", true)
        )))
        .is_empty());
    }

    /// `ReadWriteOncePod` takes one Pod; the instances of a Pod with `replicas`
    /// are Pods, so `replicas: 2` is two.
    #[test]
    fn a_read_write_once_pod_volume_takes_one_pod() {
        assert!(super::access_mode_issues(&manifest(&format!(
            "{RWOP}{}",
            pod("db", "", "db", false)
        )))
        .is_empty());
        let two = super::access_mode_issues(&manifest(&format!(
            "{RWOP}{}",
            pod("db", "replicas: 2\n  ", "db", false)
        )));
        assert_eq!(two.len(), 1, "{two:?}");
        assert!(two[0].contains("db-0, db-1"), "{two:?}");
    }

    /// A record is kept out of `--prune`/`destroy` unless it says `Delete`:
    /// no label (applied before the field) and `Retain` both keep it, and the
    /// fields carry the policy the reconciler names.
    #[test]
    fn only_a_delete_policy_lets_a_volume_be_pruned() {
        let rec = |labels: &str| -> delonix_volume::Volume {
            serde_json::from_str(&format!(
                r#"{{"name":"v","mountpoint":"/x","created_unix":0,"labels":{{"delonix.io/stack":"s"{labels}}}}}"#
            ))
            .unwrap()
        };
        for (labels, protect, policy) in [
            ("", true, "Retain"),
            (r#","delonix.io/reclaim-policy":"Retain""#, true, "Retain"),
            (r#","delonix.io/reclaim-policy":"Delete""#, false, "Delete"),
            (
                r#","delonix.io/reclaim-policy":"Delete","delonix.io/protect":"true""#,
                true,
                "Delete",
            ),
        ] {
            let a = super::actual_of("v".into(), &rec(labels));
            assert_eq!(a.protect, protect, "{labels}");
            assert_eq!(
                a.fields.get("reclaimPolicy").map(String::as_str),
                Some(policy),
                "{labels}"
            );
        }
    }
}
