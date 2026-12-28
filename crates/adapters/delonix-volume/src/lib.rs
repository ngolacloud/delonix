//! `delonix-volume` — named volumes and *bind mounts* for the Delonix Engine.
//!
//! Two kinds of mount, both **zero-copy** (the kernel shares the blocks via
//! `MS_BIND`, there is no data copy):
//! - **named volume**: a directory managed by Delonix at
//!   `<root>/volumes/<name>/_data`, which **survives** the container;
//! - **bind mount**: an arbitrary host path, mounted into the container.
//!
//! The `-v` syntax follows Docker: `name:/target` (volume) or
//! `/host/path:/target` (bind), with an optional `:ro` for read-only.

use delonix_compute::Mount;
use delonix_state::write_atomic;

pub mod archive;
mod error;
pub mod pool_dir;
pub mod pool_exec;
pub mod provider_report;
pub use error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The compute context's `WorkloadVolumes` port, backed by the volume store under
/// `root`: each `-v` specification becomes a mount.
pub struct HostVolumes {
    /// The state root the volume store lives under.
    pub root: PathBuf,
    /// Outside `default`, resolve a name only in the workload's own namespace
    /// ([`VolumeStore::resolve_spec_own`]). What the node API asks for; the CLI
    /// takes it from [`own_namespace_only`].
    pub own_only: bool,
}

/// Set by the node API on the CLI it runs, so the pod it creates is held to
/// ADR-0155 D5 in the process that resolves the mounts.
pub const OWN_NAMESPACE_ENV: &str = "DELONIX_OWN_NAMESPACE_VOLUMES";

/// Did the process that started this one ask for own-namespace mounts?
pub fn own_namespace_only() -> bool {
    std::env::var_os(OWN_NAMESPACE_ENV).is_some_and(|v| v == "1")
}

impl delonix_compute::ports::WorkloadVolumes for HostVolumes {
    fn resolve_mounts(
        &self,
        volumes: &[String],
        namespace: &str,
    ) -> delonix_model::Result<Vec<Mount>> {
        // No store is opened (or created) for a container without volumes.
        if volumes.is_empty() {
            return Ok(Vec::new());
        }
        let store = VolumeStore::open(&self.root)?;
        volumes
            .iter()
            .map(|spec| {
                if self.own_only {
                    store.resolve_spec_own(spec, namespace)
                } else {
                    store.resolve_spec_in(spec, namespace)
                }
                .map_err(Into::into)
            })
            .collect()
    }
}

/// Metadata of a named volume.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Volume {
    /// The volume name.
    pub name: String,
    /// The data directory on the host (`.../_data`).
    pub mountpoint: String,
    /// Creation instant (Unix seconds).
    pub created_unix: u64,
    /// Driver: `local` (default) or `nfs` (external TrueNAS/NFS).
    #[serde(default = "default_driver")]
    pub driver: String,
    /// For `nfs`: the *export* (`server:/path`).
    #[serde(default)]
    pub device: Option<String>,
    /// Mount options (`mount -o ...`), e.g.: `vers=4,ro`.
    #[serde(default)]
    pub options: Option<String>,
    /// Size quota in bytes (`--quota`). `None` = no limit. With privilege
    /// (root model) it is a HARD cap via a loop-mounted ext4 image; in rootless it is
    /// a MONITORED limit (measured usage, alert near the limit). [[hybrid #7]]
    #[serde(default)]
    pub quota_bytes: Option<u64>,
    /// Usage percentage above which an alert is raised (default 90).
    #[serde(default)]
    pub alert_pct: Option<u8>,
    /// Free labels (k8s style) — short, identifying, safe to show in a listing.
    /// A declarative `apply` stamps ownership here (`delonix.io/stack=<name>`),
    /// which is what makes `stack destroy`/`--prune` possible without inventing a
    /// registry of stacks that would drift out of sync. `#[serde(default)]` so
    /// every `meta.json` already on disk keeps deserializing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Free annotations — the same idea, for data that is NOT identifying and may
    /// be large (the reconciler keeps the last applied spec under
    /// `delonix.io/last-applied` here, never in `labels`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    /// The volume this one is CARVED OUT OF, for a share: a real subdirectory of
    /// another volume's mountpoint, with its own name, quota and consumers
    /// (`kind: Volume` with a `share:` block; `delonix sharevolume`).
    ///
    /// It lives here, and not in a registry beside this one, because everything
    /// else about a share — mountpoint, quota, alert threshold, creation time —
    /// was ALREADY duplicated into a second record whose only unique field was
    /// this one. Two records for one object is how the two start disagreeing,
    /// and it is why a share could not be owned by a stack: ownership is stamped
    /// in `labels`, which only this record has.
    ///
    /// `#[serde(default)]`, so every `meta.json` already on disk keeps
    /// deserializing as what it is — a volume that is nobody's subdirectory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The storage pool this volume was allocated in (`kind: Volume` with
    /// `spec.pool`, ADR-0067). Its data lives in the pool, at `mountpoint`, and
    /// goes back through the pool's driver when the volume is removed.
    ///
    /// `#[serde(default)]`: every `meta.json` already on disk is a volume in no pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
}

/// The drivers that mount a network share (as opposed to `local`/loopback).
pub fn is_network_driver(driver: &str) -> bool {
    matches!(driver, "nfs" | "cifs" | "smb" | "webdav" | "dav")
}

/// The `mount` `-t <fstype>` for each network driver. `smb` is an alias of
/// `cifs` (the kernel only knows `cifs`); `dav` of `webdav` (`davfs`).
fn mount_fstype(driver: &str) -> &'static str {
    match driver {
        "cifs" | "smb" => "cifs",
        "webdav" | "dav" => "davfs",
        _ => "nfs",
    }
}

fn default_driver() -> String {
    "local".to_string()
}

/// Human size (`512m`, `2g`, `10G`, `1048576`) → bytes. Binary suffixes
/// (k=1024, m=1024², g=1024³, t=1024⁴); a trailing `b`/`B` is accepted. `None` if invalid.
pub fn parse_size_bytes(s: &str) -> Option<u64> {
    let lower = s.trim().to_lowercase();
    let body = lower.strip_suffix('b').unwrap_or(lower.as_str());
    let (num, mult) = match body.chars().last() {
        Some('k') => (&body[..body.len() - 1], 1024u64),
        Some('m') => (&body[..body.len() - 1], 1024 * 1024),
        Some('g') => (&body[..body.len() - 1], 1024 * 1024 * 1024),
        Some('t') => (&body[..body.len() - 1], 1024u64.pow(4)),
        _ => (body, 1),
    };
    let n: f64 = num.trim().parse().ok()?;
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    // BUG FIXED HERE: `as u64` on an f64 is a SATURATING cast in Rust, so
    // `--quota 99999999999t` silently produced `u64::MAX` — a quota that
    // `inspect`/`describe` print as genuinely SET (`quota_bytes:
    // 18446744073709551615`) but that no volume can ever reach, i.e. no quota
    // at all. A value that does not fit is an input error, never a silent clamp
    // to "unlimited" (the exact opposite of what the operator asked for).
    let bytes = n * mult as f64;
    if bytes >= u64::MAX as f64 {
        return None;
    }
    Some(bytes as u64)
}

/// The result of measuring a directory tree: the bytes actually SEEN, plus how
/// many directories could not be read at all.
///
/// The second field is the whole point. `dir_usage` used to swallow every
/// `read_dir` error and return a bare `0`, which is indistinguishable from an
/// empty volume — and in rootless that is the NORMAL case, not an edge case: a
/// container in a mapped userns writes `_data` as a SUBUID, and anything that
/// `chmod 700`s its data dir (Postgres, Odoo, MySQL — every managed database)
/// becomes unreadable to the real user. The measured consequences were a
/// `describe` reporting `Usage: 0 B` over 20 MiB of real data, a `system df`
/// reporting `volumes 0 B` on a filling disk, and a rootless quota — documented
/// as a MONITORED limit, the only enforcement rootless has — that could never
/// fire. Callers must treat an incomplete measurement as *unknown*, never as
/// zero: see [`Usage::is_complete`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Bytes of every file the walk could actually stat.
    pub bytes: u64,
    /// Directories the calling uid could not `read_dir` (EACCES and friends).
    /// Non-zero → `bytes` is a LOWER BOUND, not the real usage.
    pub unreadable: u64,
}

impl Usage {
    /// `true` when every directory in the tree was readable, so `bytes` is the
    /// real usage rather than a floor.
    pub fn is_complete(&self) -> bool {
        self.unreadable == 0
    }
}

/// Quota verdict for a measured tree. `measured: false` means the walk hit
/// directories it could not read, so `in_alert`/`above_quota` are **unknown**
/// (not `false`) — the caller has to say so instead of implying compliance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuotaState {
    pub in_alert: bool,
    pub above_quota: bool,
    pub measured: bool,
}

/// Measures any tree, reporting whether the walk was complete — the free
/// function behind every `usage*` method, exposed so the mapped-userns helper
/// (`__duusage`) can reuse the exact same walk instead of a second copy that
/// could drift from it.
pub fn measure(path: &std::path::Path) -> Usage {
    dir_usage(path)
}

/// Persists a volume's `meta.json` atomically and durably.
///
/// BUG FIXED HERE: the three call sites used a bare `fs::write`, which is
/// neither. `fs::write` TRUNCATES the existing file and then writes — so a
/// crash, a full disk, or an EIO partway through leaves a **truncated
/// meta.json**, and a truncated `meta.json` does not deserialize. `list()`
/// silently skips every volume whose metadata fails to parse, and `inspect()`
/// reports `NotFound`: the volume vanishes from `volumes ls`, from `system df`,
/// and from the quota checks — while every byte of its data is still on disk.
///
/// That is precisely the shape of the cross-tenant leak this crate already
/// fixed once from the other direction (see [`VolumeStore::remove_with`]): a
/// volume that no longer exists as far as the engine is concerned, whose NAME
/// is therefore free for the next `create` to take, handing the previous
/// owner's data to whoever mounts it next.
fn write_meta(path: &std::path::Path, vol: &Volume) -> Result<()> {
    Ok(write_atomic(path, &serde_json::to_vec_pretty(vol)?)?)
}

/// Whether two paths name the same place: canonical when BOTH resolve, lexical
/// otherwise.
///
/// Canonicalization alone cannot answer the question
/// [`VolumeStore::rebase_managed_data_dir`] asks, because one of the two paths
/// comes from ANOTHER node's record and does not exist here, and `canonicalize`
/// on a missing path is an error rather than a path. Falling back to a lexical
/// comparison is what keeps a symlinked or `..`-laden path from matching by
/// accident on the host where it DOES resolve, which is the case that matters.
fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// A [`Volume`] together with the namespace that owns it.
///
/// The pair exists because the owner is NOT a field of `Volume`: it is the
/// on-disk location (`volumes/.ns/<namespace>/<name>`). Reading it back from
/// the path at each use is how two callers end up with two different answers,
/// so it is read once, here, and travels with the record.
#[derive(Clone, Debug)]
pub struct OwnedVolume {
    /// `None` = the unscoped root (no owner), NOT the `default` namespace.
    pub namespace: Option<String>,
    pub volume: Volume,
}

impl OwnedVolume {
    /// How an operator names this owner on the command line and in a report.
    pub fn owner(&self) -> &str {
        self.namespace.as_deref().unwrap_or(Self::NO_OWNER)
    }

    /// The label for a volume in the unscoped root. Not a namespace name —
    /// `valid_name` refuses the brackets, so it can never collide with one.
    pub const NO_OWNER: &'static str = "<none>";
}

/// The volume store, under `<root>/volumes`.
pub struct VolumeStore {
    root: PathBuf,
}

impl VolumeStore {
    /// Opens (creating) the volume store.
    pub fn open(base: impl Into<PathBuf>) -> Result<Self> {
        let root = base.into().join("volumes");
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// Sub-tree reserved for namespace-scoped volumes: `<root>/volumes/.ns/`.
    ///
    /// `.ns` cannot collide with a volume, ever — `valid_name` refuses a leading `.`. That
    /// is the whole reason for the odd-looking name: every other separator that came to
    /// mind (`-`, `_`, `.` inside the name) is a LEGAL character in a volume name, so any
    /// `<ns><sep><name>` encoding is ambiguous. It is the same collision class the compose
    /// project names already had to solve, and a directory boundary sidesteps it instead of
    /// encoding around it.
    const NS_SUBTREE: &'static str = ".ns";

    /// A store rooted at ONE namespace's sub-tree, so every existing method
    /// (`register_external`, `inspect`, `remove`, quotas) works on it unchanged.
    ///
    /// Creates nothing: the directory appears with the namespace's first volume,
    /// so asking about a namespace is not what makes it exist. A namespace that
    /// is not one is refused here, because here is where it becomes a path.
    pub fn open_scoped(base: impl Into<PathBuf>, namespace: &str) -> Result<Self> {
        Self {
            root: base.into().join("volumes"),
        }
        .scoped(namespace)
    }

    /// The namespaces that hold at least one scoped volume, from the UNSCOPED store.
    ///
    /// Exists so a caller can walk every namespace without knowing the on-disk
    /// layout — the sub-tree name is private precisely so it can change. A
    /// listing that has to enumerate all shares is the reason: one that shows a
    /// single namespace is how an operator deletes a parent volume believing
    /// nothing hangs off it.
    pub fn namespaces(&self) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.root.join(Self::NS_SUBTREE)) else {
            return out;
        };
        for e in rd.flatten() {
            if e.path().is_dir() {
                out.push(e.file_name().to_string_lossy().into_owned());
            }
        }
        out.sort();
        out
    }

    /// A store rooted at ONE namespace's sub-tree of THIS store.
    ///
    /// [`Self::open_scoped`] does the same from a state root; this one does it
    /// from a store already open, which is what a sweep that walks every
    /// namespace needs — it holds the unscoped store and must reach each
    /// owner's sub-tree without re-deriving the base path (re-deriving it is
    /// how a caller ends up one directory off and reports an empty namespace).
    pub fn scoped(&self, namespace: &str) -> Result<Self> {
        if !delonix_storage::pool::valid_namespace(namespace) {
            return Err(Error::InvalidNamespace(namespace.to_string()));
        }
        Ok(Self {
            root: self.root.join(Self::NS_SUBTREE).join(namespace),
        })
    }

    /// Every volume in this store INCLUDING the namespace-scoped sub-trees,
    /// each one tagged with the namespace that owns it.
    ///
    /// [`Self::list`] deliberately reads only the direct children of the root,
    /// so a namespaced volume is invisible to it. That is correct for a listing
    /// scoped to one tenant and WRONG for anything that has to account for the
    /// whole store: a reclaim sweep built on `list` walks past every tenant's
    /// data and reports the store as clean. That is not hypothetical — it is
    /// why a tenant's volumes survived every `prune` ever run on a host and
    /// were 46 of the 141 GB eventually removed by hand.
    ///
    /// `namespace: None` means the unscoped root — a volume with no owner, not
    /// a volume owned by `default`. The two are different on disk and the
    /// distinction is what lets `--namespace default` mean one of them.
    pub fn list_all(&self) -> Result<Vec<OwnedVolume>> {
        let mut out: Vec<OwnedVolume> = self
            .list()?
            .into_iter()
            .map(|volume| OwnedVolume {
                namespace: None,
                volume,
            })
            .collect();
        for ns in self.namespaces() {
            // A namespace that cannot be opened is REPORTED, never skipped: a
            // sweep that silently drops an owner is the failure this function
            // exists to end.
            let scoped = self.scoped(&ns)?;
            out.extend(scoped.list()?.into_iter().map(|volume| OwnedVolume {
                namespace: Some(ns.clone()),
                volume,
            }));
        }
        Ok(out)
    }

    /// Whether a namespace-scoped volume of this name exists, seen from the UNSCOPED store.
    fn scoped_exists(&self, namespace: &str, name: &str) -> bool {
        self.root
            .join(Self::NS_SUBTREE)
            .join(namespace)
            .join(name)
            .join("meta.json")
            .exists()
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// The root directory of a volume (`<root>/volumes/<name>`) — for recovery
    /// operations in the CLI (e.g.: rm of orphans/subuids in a mapped userns).
    pub fn volume_dir(&self, name: &str) -> PathBuf {
        self.dir(name)
    }
    fn data_dir(&self, name: &str) -> PathBuf {
        self.dir(name).join("_data")
    }
    fn meta_path(&self, name: &str) -> PathBuf {
        self.dir(name).join("meta.json")
    }

    /// `name` as every method of this store will judge it, so a caller can
    /// refuse a name before it acknowledges anything (the node API's
    /// `CreateVolume` does).
    pub fn validate_name(name: &str) -> Result<()> {
        if Self::valid_name(name) {
            Ok(())
        } else {
            Err(Error::InvalidName(name.to_string()))
        }
    }

    // BUG FIXED HERE (CRITICAL, found live by adversarial review): this charset
    // check alone accepts "." and ".." — a name made ENTIRELY of dots is still
    // "every char is alnum/-/_/.". `register_external`'s caller (`kind:
    // ShareVolume`) joins this name onto a parent path
    // (`<storage>/_data/shares/<name>`) WITHOUT normalizing — a name of ".."
    // resolves, at the OS level, to the PARENT's own `_data` directory itself:
    // total isolation bypass, and `sharevolume rm --purge-data` on it recursively
    // deletes the parent Storage's entire data. Same whitelist shape as
    // `delonix_vm::valid_vm_name` (doesn't start with `-`/`.`, never `..`) closes
    // this for every caller of this store, not just ShareVolume.
    pub fn valid_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('-')
            && !name.starts_with('.')
            && !name.contains("..")
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    }

    /// Creates a `local` volume (idempotent: returns the existing one if it already exists).
    pub fn create(&self, name: &str) -> Result<Volume> {
        if self.meta_path(name).exists() {
            return self.inspect(name); // preserves the driver/device of an already-created volume
        }
        self.create_with(name, "local", None, None)
    }

    /// Registers a volume whose data lives at an EXTERNAL `mountpoint` (not
    /// this store's own `<name>/_data` convention) — the base for
    /// `kind: ShareVolume` (`cmd::sharevolume` in the bin crate): a dedicated,
    /// ISOLATED subdirectory of an already-mounted `kind: Storage`, so N
    /// tenants can share one NFS/CIFS/WebDAV export without seeing each
    /// other's data (plain path confinement — a container that only ever
    /// bind-mounts ITS subdirectory cannot reach a sibling's). Idempotent:
    /// re-registering the same name updates `quota_bytes`/`alert_pct`
    /// in place rather than erroring, so a `ShareVolume` manifest's re-`apply`
    /// with a bumped quota just works. `mountpoint` is created if missing;
    /// this store never manages ITS lifecycle beyond that — `remove()` only
    /// ever deletes this record's OWN bookkeeping dir (`<root>/<name>/`), not
    /// `mountpoint`, so removing a share never touches the shared data.
    /// `parent` names the volume this one is carved out of (see [`Volume::parent`]).
    /// It is preserved on a re-register rather than overwritten with `None`: an
    /// idempotent re-apply must not turn a share back into a plain volume, which
    /// is how it would stop being recognised as one.
    pub fn register_external(
        &self,
        name: &str,
        mountpoint: &std::path::Path,
        quota_bytes: Option<u64>,
        alert_pct: Option<u8>,
        parent: Option<&str>,
    ) -> Result<Volume> {
        if !Self::valid_name(name) {
            return Err(Error::InvalidName(name.to_string()));
        }
        // The data this records already lives at `mountpoint` — a share's
        // carved-out directory, or a pool's allocation. A directory is made
        // when it is not there yet (a share's first registration); a path that
        // already exists is left as it is, so a block device a pool handed out
        // (an RBD image at `/dev/rbdN`) is not mistaken for a directory to
        // create.
        if !mountpoint.exists() {
            fs::create_dir_all(mountpoint)?;
        }
        fs::create_dir_all(self.dir(name))?; // this store's own per-name bookkeeping dir
        let vol = if let Ok(mut existing) = self.inspect(name) {
            existing.mountpoint = mountpoint.to_string_lossy().into_owned();
            existing.quota_bytes = quota_bytes;
            existing.alert_pct = alert_pct;
            if let Some(p) = parent {
                existing.parent = Some(p.to_string());
            }
            existing
        } else {
            Volume {
                name: name.to_string(),
                mountpoint: mountpoint.to_string_lossy().into_owned(),
                created_unix: now_unix(),
                driver: "local".to_string(),
                device: None,
                options: None,
                quota_bytes,
                alert_pct,
                labels: BTreeMap::new(),
                annotations: BTreeMap::new(),
                parent: parent.map(str::to_string),
                pool: None,
            }
        };
        write_meta(&self.meta_path(name), &vol)?;
        Ok(vol)
    }

    /// Registers a volume a storage pool driver allocated (ADR-0067): the data
    /// is at `mountpoint`, inside the pool, and `size_bytes` is the size that
    /// was asked of the pool, kept as this volume's quota.
    ///
    /// The record is written AFTER the driver allocated: the object in the pool
    /// carries the engine's stamp, so an apply that dies in between finds it
    /// again and adopts it, while a record with nothing behind it would be a
    /// volume that mounts an empty directory. Re-registering keeps the pool the
    /// volume is in — it never moves.
    pub fn register_in_pool(
        &self,
        name: &str,
        mountpoint: &std::path::Path,
        size_bytes: u64,
        alert_pct: Option<u8>,
        pool: &str,
    ) -> Result<Volume> {
        let mut vol =
            self.register_external(name, mountpoint, Some(size_bytes), alert_pct, None)?;
        if vol.pool.as_deref() != Some(pool) {
            vol.pool = Some(pool.to_string());
            write_meta(&self.meta_path(name), &vol)?;
        }
        Ok(vol)
    }

    /// Creates a volume with a driver (`local`/`nfs`). For `nfs`, it immediately
    /// mounts the *export* (`server:/path`) into the data directory — useful to
    /// connect to a TrueNAS or another NFS server. Idempotent.
    pub fn create_with(
        &self,
        name: &str,
        driver: &str,
        device: Option<String>,
        options: Option<String>,
    ) -> Result<Volume> {
        if !Self::valid_name(name) {
            return Err(Error::InvalidName(name.to_string()));
        }
        if self.meta_path(name).exists() {
            let v = self.inspect(name)?;
            self.ensure_mounted(&v)?;
            return Ok(v);
        }
        // Network drivers require a `device` (the mount target): nfs
        // `server:/export`, cifs `//server/share`, webdav `https://…`.
        if is_network_driver(driver) && device.as_deref().unwrap_or("").is_empty() {
            return Err(Error::MissingDevice(driver.to_string()));
        }
        let data = self.data_dir(name);
        fs::create_dir_all(&data)?;
        let vol = Volume {
            name: name.to_string(),
            mountpoint: data.to_string_lossy().into_owned(),
            created_unix: now_unix(),
            driver: driver.to_string(),
            device,
            options,
            quota_bytes: None,
            alert_pct: None,
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            // A volume created here owns its own data directory; only
            // `register_external` carves one out of another volume.
            parent: None,
            pool: None,
        };
        // Mount BEFORE persisting: if NFS fails, we don't leave an orphan volume.
        if let Err(e) = self.ensure_mounted(&vol) {
            // A mount that half-succeeded is left in place rather than
            // recursed into — the directory then stays for `volume rm`, which
            // refuses the same way and says why.
            if mounts_under(&self.dir(name)).is_empty() {
                let _ = fs::remove_dir_all(self.dir(name));
            }
            return Err(e);
        }
        write_meta(&self.meta_path(name), &vol)?;
        Ok(vol)
    }

    /// Merges `labels`/`annotations` into an existing volume's metadata and
    /// persists it. Used by the declarative reconciler to stamp ownership
    /// (`delonix.io/stack`) and the last applied spec.
    ///
    /// MERGES rather than replaces on purpose: a key this caller does not know
    /// about (set by an older version, or by a different tool) must survive. A
    /// key whose value is `None` is REMOVED — that is the only way to unstamp a
    /// volume that left a stack, and it has to be expressible.
    ///
    /// Read-modify-write without a lock, which is what every other mutation on
    /// this store already does (`register_external`, `set_quota`). The window is
    /// real but pre-existing and not widened here; the `Store<Container>` sibling
    /// is the one that carries an `flock`.
    pub fn set_metadata(
        &self,
        name: &str,
        labels: &[(String, Option<String>)],
        annotations: &[(String, Option<String>)],
    ) -> Result<Volume> {
        let mut vol = self.inspect(name)?;
        for (k, v) in labels {
            match v {
                Some(v) => {
                    vol.labels.insert(k.clone(), v.clone());
                }
                None => {
                    vol.labels.remove(k);
                }
            }
        }
        for (k, v) in annotations {
            match v {
                Some(v) => {
                    vol.annotations.insert(k.clone(), v.clone());
                }
                None => {
                    vol.annotations.remove(k);
                }
            }
        }
        write_meta(&self.meta_path(name), &vol)?;
        Ok(vol)
    }

    /// Repoints a MANAGED volume's data directory at this store's own `_data`,
    /// for a record that was written under another state root.
    ///
    /// This is the only mountpoint change this store ever performs, and it has
    /// one caller: `system snapshot restore` into a root other than the one the
    /// archive was taken from. A `meta.json` carries an ABSOLUTE `mountpoint`,
    /// so after such a restore every managed volume's record names a directory
    /// belonging to the SOURCE node. Measured 2026-12-05 on a fresh root: the
    /// state files went back and every volume's data was refused, because the
    /// restore only ever clears a volume's OWN `_data` and the record said the
    /// data was somewhere else. The `Manifest` of that archive documents
    /// restoring elsewhere as a legitimate use, so the two halves disagreed.
    ///
    /// Three outcomes, and only the second changes anything:
    ///
    /// * the record already names this store's `_data` — the same-root restore,
    ///   and the common case — `Ok(false)`;
    /// * it names `previous_root`'s `_data` for this same volume: repointed,
    ///   the directory created if missing, persisted — `Ok(true)`;
    /// * **anything else**: `Ok(false)`, nothing read, written or moved. An
    ///   external share ([`Self::register_external`]), a child volume carved
    ///   out of another one, a network mount or a path an archive was edited to
    ///   name is not this store's to move; the caller's own guard then refuses
    ///   to restore into it, exactly as it did before this method existed.
    ///
    /// `previous_root` is a STATE root. This store's place under its own root is
    /// what the previous location is rebuilt from, so a namespace's store
    /// ([`Self::open_scoped`]) finds the namespace's directory there.
    pub fn rebase_managed_data_dir(&self, name: &str, previous_root: &Path) -> Result<bool> {
        let mut vol = self.inspect(name)?;
        let own = self.data_dir(name);
        if same_path(Path::new(&vol.mountpoint), &own) {
            return Ok(false);
        }
        let mut previous = previous_root.join("volumes");
        if let Some((sub, ns)) = self.root.parent().zip(self.root.file_name()) {
            if sub.file_name().is_some_and(|d| d == Self::NS_SUBTREE) {
                previous = previous.join(Self::NS_SUBTREE).join(ns);
            }
        }
        let previous = previous.join(name).join("_data");
        if !same_path(Path::new(&vol.mountpoint), &previous) {
            return Ok(false);
        }
        fs::create_dir_all(&own)?;
        vol.mountpoint = own.to_string_lossy().into_owned();
        write_meta(&self.meta_path(name), &vol)?;
        Ok(true)
    }

    /// Ensures a NETWORK volume is mounted. No-op for local volumes or
    /// if it is already mounted. Best-effort: requires the type's mount helper
    /// (`mount.nfs`, `mount.cifs`, `mount.davfs`) and, typically, privilege.
    ///
    /// Supported types and their respective `mount -t`:
    /// - `nfs`   → `mount -t nfs   server:/export`  (external TrueNAS/NFS)
    /// - `cifs`/`smb` → `mount -t cifs //server/share` (Samba/Windows/TrueNAS SMB)
    /// - `webdav`/`dav` → `mount -t davfs https://…`  (Nextcloud/ownCloud WebDAV)
    pub fn ensure_mounted(&self, vol: &Volume) -> Result<()> {
        // Volume with a HARD quota (ext4 loopback): remounts the image if unmounted
        // (e.g.: after a host reboot). The REAL data lives INSIDE `data.img`; if the
        // remount fails we must NOT fall through and let the caller bind-mount the
        // empty backing directory. Serving an empty `_data` is worse than failing —
        // a database (Postgres/MySQL/Odoo) would reinitialise over it and fork or
        // destroy the tenant's dataset (V1). So a failed remount is a hard error,
        // not a silent `Ok`. In rootless there is no privileged loopback image
        // (`img.exists()` is false), so this path does not run and does not break
        // the unprivileged case.
        let img = self.loop_img(&vol.name);
        if vol.quota_bytes.is_some() && img.exists() && !is_mounted(&vol.mountpoint) {
            Self::run(
                "mount",
                &["-o", "loop", &img.to_string_lossy(), &vol.mountpoint],
            )?;
            if !is_mounted(&vol.mountpoint) {
                return Err(Error::Command {
                    context: "mount",
                    message: format!(
                        "loopback image {} did not mount on {} — refusing to serve an empty \
                         volume (the data is inside the image)",
                        img.display(),
                        vol.mountpoint
                    ),
                });
            }
        }
        if !is_network_driver(&vol.driver) || is_mounted(&vol.mountpoint) {
            return Ok(());
        }
        let fstype = mount_fstype(&vol.driver);
        let device = vol.device.as_ref().ok_or_else(|| Error::NoDevice {
            driver: vol.driver.clone(),
            name: vol.name.clone(),
        })?;
        // `--` before the positional device/mountpoint: `device` is built from a
        // `kind: Storage` manifest (`<server>:<share>`), and a server starting
        // with `-` would otherwise be read by `mount` as an option (`-r`, `-o …`)
        // rather than as an address. Not exploitable as RCE — this is argv, not a
        // shell, and `mount` runs no commands — but it is the same "a value must
        // never be mistaken for a flag" rule the ssh/scp/virsh call sites already
        // follow.
        let mut args = vec!["-t", fstype];
        if let Some(o) = &vol.options {
            args.push("-o");
            args.push(o);
        }
        args.push("--");
        args.push(device.as_str());
        args.push(vol.mountpoint.as_str());
        let ctx: &'static str = match fstype {
            "cifs" => "mount cifs",
            "davfs" => "mount webdav",
            _ => "mount nfs",
        };
        let out = std::process::Command::new("mount")
            .args(&args)
            .output()
            .map_err(|e| Error::Command {
                context: ctx,
                message: e.to_string(),
            })?;
        if !out.status.success() {
            return Err(Error::Command {
                context: ctx,
                message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    /// Lists the existing volumes.
    pub fn list(&self) -> Result<Vec<Volume>> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            // A namespace nobody has created a volume in ([`Self::scoped`]).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let path = entry?.path();
            let meta = path.join("meta.json");
            if meta.exists() {
                if let Ok(bytes) = fs::read(&meta) {
                    if let Ok(v) = serde_json::from_slice::<Volume>(&bytes) {
                        out.push(v);
                    }
                }
            }
        }
        out.sort_by_key(|v| std::cmp::Reverse(v.created_unix));
        Ok(out)
    }

    /// Inspects a volume by name.
    pub fn inspect(&self, name: &str) -> Result<Volume> {
        let meta = self.meta_path(name);
        if !meta.exists() {
            return Err(Error::NoSuchVolume(name.to_string()));
        }
        Ok(serde_json::from_slice(&fs::read(meta)?)?)
    }

    // ---- Snapshots (Block B of the Odoo plan) ---------------------------------
    // A snapshot is a tar.gz of `_data`, stored in `<vol>/_snapshots/<snap>.tar.gz`
    // (survives the container; does NOT survive `volume rm` — it is a snapshot, not an
    // external backup). Crash-consistent: taken with the workload running; for
    // application consistency (e.g.: DB), the orchestrated backup (Block C) stops/dumps.
    // In rootless the tar runs in a mapped userns (effective owner of the subuids) — see the
    // CLI (`__volsnap`); this layer only knows about paths and listing.

    /// The snapshots directory of a volume.
    pub fn snapshots_dir(&self, name: &str) -> PathBuf {
        self.dir(name).join("_snapshots")
    }

    /// The file path of a snapshot (validates the name first).
    pub fn snapshot_path(&self, volume: &str, snap: &str) -> Result<PathBuf> {
        if !safe_snapshot_name(snap) {
            return Err(Error::InvalidSnapshotName(snap.to_string()));
        }
        Ok(self.snapshots_dir(volume).join(format!("{snap}.tar.gz")))
    }

    /// Creates a snapshot of `volume` named `snap`: a tar.gz of its `_data`,
    /// written to `<vol>/_snapshots/<snap>.tar.gz`. Returns the tarball path.
    ///
    /// **The tar itself is INJECTED** (`tar`), exactly as [`Self::remove_with`]
    /// injects its tree remover, and for the same reason: in rootless the data is
    /// owned by subuids, so the pack must run in a mapped userns (the CLI's
    /// `__volsnap` re-exec), which lives above this layer — this crate knows only
    /// about paths and names. A rootful caller or a test passes a direct tar. The
    /// one implementation of "inspect → path → pack" lives here, so the Snapshot
    /// Kind and the imperative `volume snapshot create` cannot drift apart.
    ///
    /// It does NOT itself refuse an existing snapshot: the imperative command
    /// wants a conflict there, the convergent `kind: Snapshot` wants a no-op, so
    /// that decision is each caller's. The pack is expected to write atomically
    /// (tmp + rename), so a re-pack is safe.
    pub fn create_snapshot(
        &self,
        volume: &str,
        snap: &str,
        tar: &dyn Fn(
            &std::path::Path,
            &std::path::Path,
        ) -> std::result::Result<(), delonix_model::Error>,
    ) -> Result<PathBuf> {
        let v = self.inspect(volume)?;
        let tarball = self.snapshot_path(volume, snap)?;
        tar(std::path::Path::new(&v.mountpoint), &tarball).map_err(Error::Engine)?;
        Ok(tarball)
    }

    /// Lists the snapshots of a volume: `(name, bytes, mtime-unix)`.
    pub fn list_snapshots(&self, name: &str) -> Result<Vec<(String, u64, i64)>> {
        let dir = self.snapshots_dir(name);
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(&dir) else {
            return Ok(out);
        };
        for e in rd.flatten() {
            let p = e.path();
            let Some(fname) = p.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            let Some(snap) = fname.strip_suffix(".tar.gz") else {
                continue;
            };
            let md = e.metadata().ok();
            let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = md
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            out.push((snap.to_string(), size, mtime));
        }
        out.sort_by_key(|s| s.2); // oldest first
        Ok(out)
    }

    /// Deletes a snapshot.
    pub fn remove_snapshot(&self, volume: &str, snap: &str) -> Result<()> {
        let p = self.snapshot_path(volume, snap)?;
        if !p.exists() {
            return Err(Error::NoSuchSnapshot {
                snap: snap.to_string(),
                volume: volume.to_string(),
            });
        }
        fs::remove_file(p)?;
        Ok(())
    }

    /// Removes a volume (and its data). Unmounts first if it is `nfs`.
    pub fn remove(&self, name: &str) -> Result<()> {
        self.remove_with(name, None)
    }

    /// [`Self::remove`] with an injectable tree remover for data this process
    /// cannot unlink directly.
    ///
    /// **THE ORDER IS THE WHOLE POINT — this fixes a confirmed cross-tenant
    /// data leak.** This used to be a bare `fs::remove_dir_all(dir)`. In
    /// rootless, `_data` written by a container in a mapped userns belongs to a
    /// SUBUID, so `remove_dir_all` hits EACCES — but only AFTER it has already
    /// unlinked `meta.json`, because it deletes entries as it walks. The
    /// observed result: `rm` reported `Permission denied`, the volume vanished
    /// from `ls`/`inspect`/`system df`, and every byte stayed on disk. A later
    /// `create` of the SAME name then succeeded, reported `usage: 0 bytes`, and
    /// handed the previous owner's data to whoever mounted it — where volume names
    /// derive from app or addon names, tenant B silently inherits
    /// tenant A's database. Three orphans in exactly this state were found on a
    /// live host.
    ///
    /// So: **data first, bookkeeping last, and nothing at all is unlinked if
    /// the data cannot be removed** — a failed `rm` now leaves a volume that is
    /// still fully visible and still fully its owner's.
    ///
    /// `rmtree` lets the CLI inject `delonix_linux::remove_tree_mapped` (the
    /// same mapped-userns helper `system prune` already uses) so subuid-owned
    /// data actually goes away instead of leaving a volume that no command can
    /// delete. Without the hook, the plain `fs` path is used and a subuid tree
    /// surfaces as a clean error.
    ///
    /// For a volume registered via [`Self::register_external`] (`kind:
    /// ShareVolume`) the external `mountpoint` is NOT under `dir`, so it is
    /// untouched here — unchanged behaviour, and the reason removing a share
    /// never destroys the shared data.
    pub fn remove_with(&self, name: &str, rmtree: Option<&dyn Fn(&std::path::Path)>) -> Result<()> {
        let dir = self.dir(name);
        if !dir.exists() {
            return Err(Error::NoSuchVolume(name.to_string()));
        }
        let mut umount_said = String::new();
        if let Ok(v) = self.inspect(name) {
            // unmount nfs OR the hard-quota loopback before deleting the data.
            if (is_network_driver(&v.driver) || v.quota_bytes.is_some())
                && is_mounted(&v.mountpoint)
            {
                if let Ok(o) = std::process::Command::new("umount")
                    .arg(&v.mountpoint)
                    .output()
                {
                    umount_said = String::from_utf8_lossy(&o.stderr).trim().to_string();
                }
            }
        }
        // Nothing is deleted THROUGH a mount. `remove_dir_all` does not stop at
        // a mount point, so a share whose `umount` failed (EBUSY: a backup
        // reading it, a shell in it) had the NAS export's contents wiped.
        refuse_mounted_under(&dir, name, &umount_said)?;
        // 1) everything EXCEPT the metadata. Any failure here propagates with
        //    the record still intact.
        let meta = self.meta_path(name);
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path == meta {
                continue;
            }
            if path.is_dir() && !path.is_symlink() {
                if let Some(rm) = rmtree {
                    rm(&path);
                }
                if path.exists() {
                    fs::remove_dir_all(&path)?;
                }
            } else {
                fs::remove_file(&path)?;
            }
        }
        // 2) only now the bookkeeping, and only once the data is provably gone.
        if meta.exists() {
            fs::remove_file(&meta)?;
        }
        fs::remove_dir(&dir)?;
        Ok(())
    }

    // ---- Quota (#7, hybrid) --------------------------------------------------
    // ROOT model (privileged): HARD cap via a loop-mounted ext4 image on `_data`
    // (writes fail with ENOSPC when full; resize2fs grows it hot). ROOTLESS model
    // (monitor): the quota is a measured limit — `usage()`+`over_quota()`
    // expose the state and the alert; there is no hard cap (losetup needs CAP_SYS_ADMIN).

    fn loop_img(&self, name: &str) -> PathBuf {
        self.dir(name).join("data.img")
    }

    /// REAL usage in bytes of the volume (`du` of `_data`, recursive). For volumes with
    /// loopback, reflects what is used inside the ext4; for local ones, the data size.
    ///
    /// Prefer [`Self::usage_checked`] for anything a human or a quota decision
    /// reads: this returns a bare number and so cannot tell "empty" from
    /// "unreadable" (see [`Usage`]).
    pub fn usage(&self, name: &str) -> u64 {
        dir_usage(&self.data_dir(name)).bytes
    }

    /// Like [`Self::usage`], but reports whether the walk was COMPLETE.
    pub fn usage_checked(&self, name: &str) -> Usage {
        dir_usage(&self.data_dir(name))
    }

    /// Like [`Self::usage`], but for ANY path — not just this store's own
    /// `<name>/_data` convention. Lets a caller (e.g. `kind: ShareVolume`,
    /// which registers volumes via [`Self::register_external`] with a
    /// `mountpoint` OUTSIDE this store) measure the SAME way without
    /// duplicating the walk.
    pub fn usage_at(&self, path: &std::path::Path) -> u64 {
        dir_usage(path).bytes
    }

    /// Like [`Self::usage_at`], but reports whether the walk was COMPLETE.
    pub fn usage_at_checked(&self, path: &std::path::Path) -> Usage {
        dir_usage(path)
    }

    /// Carries whether the usage was actually measurable — an unreadable
    /// subtree must not read as "within quota". The one form of this check:
    /// the unchecked `quota_state`/`quota_state_at` that used to sit beside
    /// it had zero callers outside their own tests and the exact bug
    /// `refuse_shrink_below` fixes elsewhere in this file (an incomplete
    /// measurement reading as "fine"), so they were removed rather than kept
    /// as a trap for the next caller who reaches for the shorter name.
    pub fn quota_state_checked(&self, vol: &Volume) -> QuotaState {
        let u = self.usage_checked(&vol.name);
        quota_state_checked_of(u, vol.quota_bytes, vol.alert_pct)
    }

    /// [`Self::quota_state_checked`] for an arbitrary path/limit (the
    /// `kind: ShareVolume` case — see [`Self::usage_at_checked`]), for a
    /// caller tracking quota against an external path/limit of its own.
    pub fn quota_state_at_checked(
        &self,
        path: &std::path::Path,
        quota_bytes: Option<u64>,
        alert_pct: Option<u8>,
    ) -> QuotaState {
        quota_state_checked_of(self.usage_at_checked(path), quota_bytes, alert_pct)
    }

    fn run(cmd: &str, args: &[&str]) -> Result<()> {
        let out = std::process::Command::new(cmd)
            .args(args)
            .output()
            .map_err(|e| Error::Command {
                context: "quota",
                message: format!("{cmd}: {e}"),
            })?;
        if !out.status.success() {
            return Err(Error::Command {
                context: "quota",
                message: format!(
                    "{cmd} {}: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        Ok(())
    }

    /// Finds the loop device serving the image, if any — native `losetup -j`
    /// over sysfs (see [`loopdev::find`]).
    fn loop_dev(img: &std::path::Path) -> Option<String> {
        loopdev::find(img)
    }

    /// Ensures the ext4 image (privileged) with `quota` bytes is mounted on `_data`.
    /// Creates it the 1st time (empty volume) or resizes it hot (grows: truncate +
    /// online resize2fs). Returns `Err` if privilege/tools are missing.
    fn apply_loopback(&self, name: &str, quota: u64) -> Result<()> {
        let img = self.loop_img(name);
        let data = self.data_dir(name);
        let data_s = data.to_string_lossy().into_owned();
        if !img.exists() {
            // we only create a loopback over an EMPTY `_data` (otherwise we'd hide data).
            refuse_loopback_on_nonempty(self.usage_checked(name))?;
            // sparse image the size of the quota → ext4 → loop mount.
            Self::run(
                "truncate",
                &["-s", &quota.to_string(), &img.to_string_lossy()],
            )?;
            Self::run(
                "mkfs.ext4",
                &["-q", "-F", "-m", "0", &img.to_string_lossy()],
            )?;
            fs::create_dir_all(&data)?;
            Self::run("mount", &["-o", "loop", &img.to_string_lossy(), &data_s])?;
            return Ok(());
        }
        // image already exists → ensure mounted and resize to the new quota.
        if !is_mounted(&data_s) {
            Self::run("mount", &["-o", "loop", &img.to_string_lossy(), &data_s])?;
        }
        let cur = fs::metadata(&img).map(|m| m.len()).unwrap_or(0);
        if quota > cur {
            // GROW hot: increase the image and the fs (online).
            Self::run(
                "truncate",
                &["-s", &quota.to_string(), &img.to_string_lossy()],
            )?;
            let dev = Self::loop_dev(&img).ok_or_else(|| Error::Command {
                context: "quota",
                message: "loop device not found".into(),
            })?;
            loopdev::set_capacity(&dev)?; // native LOOP_SET_CAPACITY (losetup -c fallback)
            Self::run("resize2fs", &[&dev])?; // online grow
        } else if quota < cur {
            // SHRINK: ext4 does not shrink online — do it offline (unmount/resize/mount).
            // Refuses if busy (container in use), if the measurement could not
            // see everything (see `refuse_shrink_below`), or if the quota <
            // current usage.
            refuse_shrink_below(self.usage_checked(name), quota)?;
            if std::process::Command::new("umount")
                .arg(&data_s)
                .output()
                .map(|o| !o.status.success())
                .unwrap_or(true)
            {
                return Err(Error::InUse);
            }
            let blocks = format!("{}s", quota / 512); // resize2fs accepts size in sectors
                                                      // resize2fs needs e2fsck before shrinking; temporary loop.
            Self::run("e2fsck", &["-f", "-y", &img.to_string_lossy()]).ok();
            Self::run("resize2fs", &[&img.to_string_lossy(), &blocks])?;
            Self::run(
                "truncate",
                &["-s", &quota.to_string(), &img.to_string_lossy()],
            )?;
            Self::run("mount", &["-o", "loop", &img.to_string_lossy(), &data_s])?;
        }
        Ok(())
    }

    /// Sets (or removes) a volume's quota. `privileged` (root model) enables the
    /// HARD cap via ext4 loopback; otherwise it stays in MONITOR mode (only persists the limit).
    /// `quota=None` removes the limit (does not undo an already-created loopback).
    pub fn set_quota(
        &self,
        name: &str,
        quota: Option<u64>,
        alert_pct: Option<u8>,
        privileged: bool,
    ) -> Result<Volume> {
        let mut vol = self.inspect(name)?;
        if let (Some(q), true) = (quota, privileged) {
            self.apply_loopback(name, q)?;
        }
        vol.quota_bytes = quota;
        if alert_pct.is_some() {
            vol.alert_pct = alert_pct;
        }
        write_meta(&self.meta_path(name), &vol)?;
        Ok(vol)
    }

    /// `resolve_spec` for a workload in `namespace`.
    ///
    /// A named volume resolves in this order, and the order is the whole point:
    ///
    /// 1. the namespace's own volume (`.ns/<namespace>/<name>`), so `-v db:/data` in
    ///    `teamA` reaches `teamA`'s `db` and never `teamB`'s — also when the root has a
    ///    `db`: a name in the root must not stop every other namespace from using it
    ///    (ADR-0155 D4);
    /// 2. the global volume (`<name>`) — every plain `delonix volume create`, and every
    ///    share that predates the scoping: nothing that exists today stops resolving.
    ///
    /// **In `default`, a name in BOTH places is refused.** The root and the `default`
    /// sub-tree are both shown as `default`, so nothing tells which one was meant.
    ///
    /// On-demand creation (the Docker-like behaviour of `-v newname:/x`) stays GLOBAL: a
    /// name nobody declared is not a namespaced share, and creating it scoped would make
    /// the same command produce a different volume per namespace by accident.
    pub fn resolve_spec_in(&self, spec: &str, namespace: &str) -> Result<Mount> {
        let src = spec.split(':').next().unwrap_or_default();
        let named = !src.is_empty() && !src.starts_with('/') && !src.starts_with('.');
        if named {
            return self.store_for(src, namespace)?.resolve_spec(spec);
        }
        self.resolve_spec(spec)
    }

    /// The store a workload of `namespace` finds the volume `name` in, by the
    /// order [`Self::resolve_spec_in`] documents. The root when neither has it.
    pub fn store_for(&self, name: &str, namespace: &str) -> Result<Self> {
        if !self.scoped_exists(namespace, name) {
            return Ok(Self {
                root: self.root.clone(),
            });
        }
        if matches!(namespace, "" | "default") && self.meta_path(name).exists() {
            return Err(Error::Ambiguous {
                src: name.to_string(),
                namespace: namespace.to_string(),
            });
        }
        self.scoped(namespace)
    }

    /// [`Self::resolve_spec_in`] without its second step: outside `default`, a
    /// name that is not in the workload's namespace is not found (ADR-0155 D5).
    /// Never taken from the root, and never created. Checked where the mount is
    /// resolved, so a volume deleted meanwhile cannot turn into another one.
    pub fn resolve_spec_own(&self, spec: &str, namespace: &str) -> Result<Mount> {
        let src = spec.split(':').next().unwrap_or_default();
        let named = !src.is_empty() && !src.starts_with('/') && !src.starts_with('.');
        if !named || matches!(namespace, "" | "default") {
            return self.resolve_spec_in(spec, namespace);
        }
        let own = self.scoped(namespace)?;
        if !own.meta_path(src).exists() {
            return Err(Error::NoSuchVolume(format!(
                "'{src}' in namespace '{namespace}': a workload created through the node API \
                 mounts only the volumes of its own namespace"
            )));
        }
        own.resolve_existing(spec, src)
    }

    /// [`Self::resolve_spec`] for a name that must already be here: `inspect`
    /// where that one creates.
    fn resolve_existing(&self, spec: &str, name: &str) -> Result<Mount> {
        self.resolve_with(spec, &|_| self.inspect(name))
    }

    /// Translates a `-v` specification into a [`Mount`], with NO namespace scoping.
    ///
    /// - `name:/target[:ro]` → named volume (created if it does not exist);
    /// - `/host:/target[:ro]` (or `./rel`) → *bind mount* of a host path.
    ///
    /// Prefer [`Self::resolve_spec_in`] for anything that runs on behalf of a workload:
    /// this one cannot see a namespaced `ShareVolume`.
    pub fn resolve_spec(&self, spec: &str) -> Result<Mount> {
        self.resolve_with(spec, &|name| self.create(name))
    }

    /// Reads the specification; `volume` answers for a named one.
    fn resolve_with(&self, spec: &str, volume: &dyn Fn(&str) -> Result<Volume>) -> Result<Mount> {
        let parts: Vec<&str> = spec.split(':').collect();
        if parts.len() < 2 || parts.len() > 3 {
            return Err(Error::InvalidSpec(spec.to_string()));
        }
        let src = parts[0];
        let target = parts[1];
        // 3rd field: only `ro`/`rw` recognized. Before, ANY other option
        // (`z`/`Z` SELinux, `U`, propagation) was SILENTLY ignored — the
        // bind mounted without the SELinux label and failed on RHEL/Fedora enforcing
        // with the user believing `:z` was handled. Fail-closed: explicit
        // error (finding from the Docker/Podman analysis; "no silent failure").
        // Propagation joined `ro`/`rw` here; SELinux labels did NOT, and the
        // error still says so rather than accepting them and doing nothing.
        let (readonly, propagation) = match parts.get(2) {
            None | Some(&"rw") => (false, None),
            Some(&"ro") => (true, None),
            Some(&"private") | Some(&"rprivate") => (false, Some("private".to_string())),
            Some(&"rslave") | Some(&"slave") => (false, Some("rslave".to_string())),
            Some(&"rshared") | Some(&"shared") => (false, Some("rshared".to_string())),
            Some(&"ro,rslave") => (true, Some("rslave".to_string())),
            Some(&"ro,rshared") => (true, Some("rshared".to_string())),
            Some(&"ro,rprivate") | Some(&"ro,private") => (true, Some("private".to_string())),
            Some(other) => return Err(Error::UnsupportedBindOption(other.to_string())),
        };
        if !target.starts_with('/') {
            return Err(Error::RelativeTarget(target.to_string()));
        }

        let source = if src.starts_with('/') || src.starts_with('.') {
            // bind mount of a host path
            // `canonicalize` also fails with EACCES on a parent directory and
            // with ELOOP; "does not exist" would send the operator to the wrong
            // question in both.
            let p = fs::canonicalize(src).map_err(|e| {
                delonix_model::Error::not_found_or_io(e, || format!("bind path {src}"))
            })?;
            p.to_string_lossy().into_owned()
        } else {
            // named volume (creates on demand, like Docker; mounts the NFS if applicable)
            let vol = volume(src)?;
            self.ensure_mounted(&vol)?;
            vol.mountpoint
        };

        Ok(Mount {
            source,
            target: target.to_string(),
            readonly,
            propagation,
            optional: false,
        })
    }
}

/// Recursive directory size in bytes — the shared implementation behind
/// [`VolumeStore::usage`]/[`VolumeStore::usage_at`].
///
/// **Counts what `du` counts**, because that is what this number is used for:
/// allocated blocks (`st_blocks * 512`), with hardlinked files counted ONCE.
///
/// BUG FIXED HERE. This used to sum `m.len()` — the *apparent* size, with no
/// inode deduplication — while its own doc called it "`du` of `_data`". Two
/// independent errors, in opposite directions, on the number that IS the
/// rootless quota (the only enforcement rootless has, since `losetup` needs
/// CAP_SYS_ADMIN):
///
///  * **Hardlinks counted N times.** A tree with heavy linking (package
///    caches, `node_modules`, deduplicated OCI layers) over-reports, so a
///    volume trips its quota while genuinely holding far less.
///  * **Apparent size, not blocks.** Sparse files count at full nominal
///    length — including this crate's OWN hard-quota image, which
///    `apply_loopback` creates with `truncate -s <quota>`: an EMPTY volume with
///    a 100 GB quota reported 100 GB used. In the other direction, many tiny
///    files under-report, because each still occupies a whole block.
///
/// Measured on a real host store (~94 GiB): the old walk came out **+4.9 %**
/// against `du`, the two errors partially cancelling. The cancellation is
/// luck — it depends entirely on the workload mix, so the error was neither
/// bounded nor predictable in the direction that matters.
///
/// Blocks also make the two quota models agree: the hard cap is an ext4 image,
/// and ext4 raises ENOSPC on allocated blocks, not on apparent bytes.
fn dir_usage(p: &std::path::Path) -> Usage {
    dir_usage_parallel(p, walk_threads())
}

/// How many threads the walk uses.
///
/// **Eight, and the number is measured rather than picked.** On the store this
/// was written against (431 426 inodes under `layers/`, 188 781 under
/// `volumes/`, NVMe), walking 120 subtrees:
///
/// ```text
/// 1 thread    1.098 s
/// 8 threads   0.381 s
/// 16 threads  0.360 s
/// ```
///
/// The curve is flat after 8: this is a syscall-bound walk, not a bandwidth-
/// bound one, so more threads buy contention rather than throughput. Capped by
/// the machine's real parallelism so a 2-core node does not spawn eight.
///
/// `DELONIX_WALK_THREADS=1` restores the sequential walk — the escape hatch for
/// a filesystem where concurrent `readdir` is a bad idea (a network mount with
/// a single server-side queue), and the switch the equivalence test uses.
fn walk_threads() -> usize {
    if let Some(n) = std::env::var("DELONIX_WALK_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return n.max(1);
    }
    std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(1)
}

/// The recursive walk, spread over `threads` workers pulling from a shared
/// queue of directories.
///
/// # Why a queue and not "one thread per top-level entry"
///
/// The two shapes this measures are opposites. `layers/` is 118 sibling
/// subtrees — splitting the top level parallelises it perfectly. A single
/// volume is `<name>/_data/…`, ONE entry at the top and everything below it, and
/// splitting the top level there buys exactly nothing. A work queue handles
/// both, because it distributes directories as they are discovered rather than
/// as they happen to be arranged at the root.
///
/// # Why the hardlink set is merged rather than shared
///
/// `dir_usage`'s contract is that an inode reachable through several names is
/// charged ONCE — it is the number that enforces the rootless quota. A
/// `Mutex<HashSet>` touched per file would put a lock on the hot path of a
/// walk whose whole cost is per-file syscalls. Instead each worker records a
/// multiply-linked inode in its OWN `(dev, ino) -> bytes` map and charges it to
/// nothing; the parent merges the maps at the end, where a duplicate key
/// overwrites with the same value and each distinct inode is therefore counted
/// exactly once. Same answer, no shared state during the walk, and no second
/// pass over the tree — there is a test pinning the two walks to the identical
/// byte count.
fn dir_usage_parallel(p: &std::path::Path, threads: usize) -> Usage {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Condvar, Mutex};

    if threads <= 1 {
        // Only inodes with nlink > 1 are remembered — the overwhelming majority
        // of files are unlinked-once, and storing every one of them would make
        // peak memory proportional to the file COUNT of the tree rather than to
        // the number of actual hardlinks.
        let mut seen_links: std::collections::HashSet<(u64, u64)> =
            std::collections::HashSet::new();
        return dir_usage_inner(p, &mut seen_links);
    }

    /// Pending directories, plus how many workers are mid-directory. The count
    /// is what distinguishes "no work left, ever" from "no work right now,
    /// because somebody is about to push some" — without it the workers exit on
    /// the first empty queue and the walk silently returns a partial answer.
    struct Queue {
        pending: Vec<std::path::PathBuf>,
        busy: usize,
    }

    let q = Arc::new((
        Mutex::new(Queue {
            pending: vec![p.to_path_buf()],
            busy: 0,
        }),
        Condvar::new(),
    ));

    type Links = std::collections::HashMap<(u64, u64), u64>;
    let mut totals: Vec<(Usage, Links)> = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let q = Arc::clone(&q);
            handles.push(scope.spawn(move || {
                let (lock, cv) = &*q;
                let mut out = Usage::default();
                let mut links: Links = Links::new();
                loop {
                    let dir = {
                        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(d) = g.pending.pop() {
                                g.busy += 1;
                                break Some(d);
                            }
                            if g.busy == 0 {
                                // Nothing queued and nobody producing: done.
                                cv.notify_all();
                                break None;
                            }
                            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let Some(dir) = dir else { break };

                    let mut found = Vec::new();
                    match std::fs::read_dir(&dir) {
                        Err(_) => out.unreadable += 1,
                        Ok(rd) => {
                            for e in rd.flatten() {
                                let Ok(ft) = e.file_type() else { continue };
                                if ft.is_dir() {
                                    found.push(e.path());
                                } else if let Ok(m) = e.metadata() {
                                    if m.nlink() > 1 {
                                        // Charged once, by the parent, after the
                                        // per-worker maps are merged.
                                        links.insert((m.dev(), m.ino()), allocated_bytes(&m));
                                    } else {
                                        out.bytes += allocated_bytes(&m);
                                    }
                                }
                            }
                        }
                    }

                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.pending.append(&mut found);
                    g.busy -= 1;
                    cv.notify_all();
                }
                (out, links)
            }));
        }
        for h in handles {
            if let Ok(r) = h.join() {
                totals.push(r);
            }
        }
    });

    let mut out = Usage::default();
    let mut all_links: Links = Links::new();
    for (u, links) in totals {
        out.bytes += u.bytes;
        out.unreadable += u.unreadable;
        all_links.extend(links);
    }
    // Each distinct inode once, whichever worker (or workers) saw it.
    out.bytes += all_links.values().sum::<u64>();
    out
}

/// Bytes a file actually occupies on disk, `du`-style: `st_blocks` is defined
/// by POSIX in 512-byte units regardless of the filesystem's own block size.
fn allocated_bytes(m: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.blocks().saturating_mul(512)
}

/// The single-threaded walk. Still the reference implementation: it is what
/// `DELONIX_WALK_THREADS=1` selects, and what the equivalence test measures the
/// parallel walk against.
fn dir_usage_inner(
    p: &std::path::Path,
    seen_links: &mut std::collections::HashSet<(u64, u64)>,
) -> Usage {
    use std::os::unix::fs::MetadataExt;
    let mut out = Usage::default();
    let Ok(rd) = fs::read_dir(p) else {
        // The directory itself is unreadable — count it instead of pretending
        // the subtree is empty. See [`Usage`] for why this mattered in practice.
        out.unreadable += 1;
        return out;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            let sub = dir_usage_inner(&e.path(), seen_links);
            out.bytes += sub.bytes;
            out.unreadable += sub.unreadable;
        } else if let Ok(m) = e.metadata() {
            // A file reachable through several names must be charged once, or
            // the same blocks are billed to the volume as many times as it is
            // linked. Keyed on (dev, ino): an inode number alone is only unique
            // WITHIN a filesystem, and a volume tree can span mount points.
            if m.nlink() > 1 && !seen_links.insert((m.dev(), m.ino())) {
                continue;
            }
            out.bytes += allocated_bytes(&m);
        }
    }
    out
}

/// Whether a hard-quota SHRINK to `quota` bytes is safe given a measured
/// `used`. Refuses when the walk could not read everything — `used.bytes` is
/// then a LOWER BOUND, not the real usage (see [`Usage`]) — because shrinking
/// the ext4 loopback on an unverified number can truncate data the walk
/// simply never saw, the exact failure [`Usage::is_complete`] exists to let a
/// caller catch instead of silently trusting a floor. Pure, so the decision
/// is testable without the loop device and root `apply_loopback` otherwise
/// needs for every other step of a shrink.
fn refuse_shrink_below(used: Usage, quota: u64) -> Result<()> {
    if !used.is_complete() {
        return Err(Error::UsageUnmeasurable);
    }
    if used.bytes > quota {
        return Err(Error::QuotaBelowUsage);
    }
    Ok(())
}

/// Whether creating a NEW hard-quota loopback over `_data` is safe given a
/// measured `used` — it must be genuinely empty, or the image masks real
/// data instead of refusing the way [`Error::QuotaOnNonEmpty`] promises. The
/// same reasoning as [`refuse_shrink_below`]: on an incomplete measurement,
/// `used.bytes == 0` is indistinguishable from "actually empty" and from
/// "the only thing in here was a directory this walk could not read".
fn refuse_loopback_on_nonempty(used: Usage) -> Result<()> {
    if !used.is_complete() {
        return Err(Error::UsageUnmeasurable);
    }
    if used.bytes > 0 {
        return Err(Error::QuotaOnNonEmpty);
    }
    Ok(())
}

fn quota_state_checked_of(
    used: Usage,
    quota_bytes: Option<u64>,
    alert_pct: Option<u8>,
) -> QuotaState {
    if !used.is_complete() {
        return QuotaState {
            in_alert: false,
            above_quota: false,
            measured: false,
        };
    }
    let (in_alert, above_quota) = quota_state_of(used.bytes, quota_bytes, alert_pct);
    QuotaState {
        in_alert,
        above_quota,
        measured: true,
    }
}

/// `(in_alert, above_quota)` from a measured `used` against `quota_bytes`/`alert_pct`.
///
/// BUG FIXED HERE: this was `used * 100 >= q * pct`, and **both** products
/// overflow `u64`. `q * pct` goes over for any quota above ~182 PB with the
/// default 90 % — and `parse_size_bytes` explicitly accepts `1024t` (there is a
/// test asserting it), which is 1.15 EB. The workspace's `[profile.release]`
/// does not enable `overflow-checks`, so in a release build the multiplication
/// **wraps silently** and the alert verdict comes out arbitrary; in debug it
/// panics instead. Either way the operator is not told anything true.
///
/// Rewritten as a division on the larger side, which cannot overflow: comparing
/// `used / q` against `pct / 100` via `used >= q / 100 * pct` would lose
/// precision on small quotas, so the comparison is done in `u128` — exact for
/// every `u64` input, with no branch on magnitude to get wrong.
///
/// `alert_pct` is also clamped to 100: it is a `u8`, so nothing stopped an
/// operator (or a manifest) from setting 200, which silently meant "alert at
/// twice the quota", i.e. an alert that fires only after the limit is already
/// blown — the opposite of an early warning.
fn quota_state_of(used: u64, quota_bytes: Option<u64>, alert_pct: Option<u8>) -> (bool, bool) {
    match quota_bytes {
        Some(q) if q > 0 => {
            let pct = alert_pct.unwrap_or(90).min(100) as u128;
            let in_alert = used as u128 * 100 >= q as u128 * pct;
            (in_alert, used >= q)
        }
        _ => (false, false),
    }
}

use delonix_node::now_unix;

/// Safe snapshot name: `[A-Za-z0-9._-]+`, no path traversal.
pub fn safe_snapshot_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `true` if `path` is an active mount point (queries `/proc/mounts`).
fn is_mounted(path: &str) -> bool {
    fs::read_to_string("/proc/mounts")
        .map(|s| {
            s.lines().any(|l| {
                l.split_whitespace()
                    .nth(1)
                    .is_some_and(|m| unescape_mount_field(m) == path)
            })
        })
        .unwrap_or(false)
}

/// A mount-table field as the path it names. The kernel escapes space, tab,
/// newline and backslash as `\NNN` octal (`/srv/my\040share`), so comparing
/// the raw field to a path missed every mountpoint with one of those in it.
/// PURE.
fn unescape_mount_field(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every mount point at or below `dir`, from this process's mount table.
fn mounts_under(dir: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    mounts_under_in(&text, dir)
}

/// [`mounts_under`] over a given `mountinfo` text. PURE.
fn mounts_under_in(mountinfo: &str, dir: &Path) -> Vec<String> {
    let base = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    mountinfo
        .lines()
        .filter_map(|l| l.split_whitespace().nth(4))
        .map(unescape_mount_field)
        .filter(|m| Path::new(m).starts_with(&base))
        .collect()
}

/// Refuses to delete a volume directory something is still mounted in.
fn refuse_mounted_under(dir: &Path, name: &str, umount_said: &str) -> Result<()> {
    let busy = mounts_under(dir);
    if busy.is_empty() {
        return Ok(());
    }
    let why = if umount_said.is_empty() {
        String::new()
    } else {
        format!(" (umount: {umount_said})")
    };
    Err(Error::Engine(delonix_model::Error::Conflict(format!(
        "volume '{name}' is still mounted at {}{why} — nothing was deleted, since deleting \
         through a mount would wipe the share itself; stop what holds it and retry",
        busy.join(", ")
    ))))
}

/// Native loop-device control (KRN-0014). The two loopback-quota paths used to
/// shell out to the `losetup` binary; here they talk to the kernel directly, so
/// the runtime no longer depends on util-linux being installed on the host. Each
/// native call keeps the `losetup` binary as a fallback for kernels that predate
/// the ioctl, so we never regress where the native path is unavailable.
///
/// Note on scope: the actual *attach* of an image to a loop device is done
/// elsewhere by `mount -o loop` (the kernel auto-allocates the device), so
/// `LOOP_CTL_GET_FREE`/`LOOP_CONFIGURE` have no call site here — this module
/// only covers the two things that did run `losetup`: finding the device that
/// backs an image (`losetup -j`) and re-reading a grown backing (`losetup -c`).
mod loopdev {
    use super::{Error, Result, VolumeStore};
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};

    /// `LOOP_SET_CAPACITY` (`_IO(0x4C, 0x07)` in `<linux/loop.h>`): asks the
    /// kernel to re-read the backing file's size into the device — the native
    /// form of `losetup -c`. The ioctl takes no data argument.
    pub(crate) const LOOP_SET_CAPACITY: u64 = 0x4C07;

    /// Re-reads a freshly-grown backing file into its loop device
    /// (`losetup -c <dev>`), so the kernel sees the new size without detaching.
    ///
    /// Tries the native `LOOP_SET_CAPACITY` ioctl first; on a kernel that does
    /// not implement it (`ENOTTY`/`EINVAL`) it falls back to the `losetup`
    /// binary. Any other errno (e.g. `EPERM`, `ENODEV`) is a real failure and
    /// surfaces as such rather than being papered over by the fallback.
    pub(crate) fn set_capacity(dev: &str) -> Result<()> {
        match set_capacity_ioctl(dev) {
            Ok(()) => Ok(()),
            Err(e) if is_unsupported(&e) => VolumeStore::run("losetup", &["-c", dev]),
            Err(e) => Err(Error::Command {
                context: "quota",
                message: format!("losetup -c {dev}: {e}"),
            }),
        }
    }

    fn set_capacity_ioctl(dev: &str) -> std::io::Result<()> {
        // Read access is enough: the ioctl only re-reads the backing size, it
        // does not write to the device.
        let f = std::fs::OpenOptions::new().read(true).open(dev)?;
        // SAFETY: `LOOP_SET_CAPACITY` takes no data argument (the trailing `0`
        // is ignored by the kernel); `f` is an open loop-device fd that lives for
        // the whole call, and the negative return code is converted to an error.
        let rc = unsafe { libc::ioctl(f.as_raw_fd(), LOOP_SET_CAPACITY as _, 0) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// An ioctl the running kernel does not implement — the only errors for which
    /// falling back to the `losetup` binary is correct (an installed tool may
    /// know a path this kernel header predates). Every other errno is a genuine
    /// failure that must not be hidden.
    pub(crate) fn is_unsupported(e: &std::io::Error) -> bool {
        matches!(e.raw_os_error(), Some(libc::ENOTTY) | Some(libc::EINVAL))
    }

    /// Finds the loop device backing `img`, if any — the native form of
    /// `losetup -j <img>`. Reads `/sys/block/loop*/loop/backing_file` (the very
    /// source `losetup -j` consults) instead of spawning the binary. Only when
    /// sysfs cannot be read at all (e.g. `/sys` not mounted) does it fall back to
    /// `losetup -j`; a readable sysfs with no match is an honest "no device".
    pub(crate) fn find(img: &Path) -> Option<String> {
        match find_in_sysfs(Path::new("/sys/block"), img) {
            Ok(found) => found,
            Err(_) => find_via_losetup(img),
        }
    }

    /// The sysfs scan behind [`find`], parameterised on the `sys/block` root so
    /// it can be tested without a live kernel.
    pub(crate) fn find_in_sysfs(sys_block: &Path, img: &Path) -> std::io::Result<Option<String>> {
        // Compare RESOLVED paths: the backing_file was absolute at attach time,
        // but symlinks or `..` on either side must not turn a real hit into a
        // miss (which would leave the grown image un-resized).
        let want = std::fs::canonicalize(img).unwrap_or_else(|_| img.to_path_buf());
        for entry in std::fs::read_dir(sys_block)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("loop") {
                continue;
            }
            // Non-loop block devices, and loop devices with nothing attached,
            // have no such file — skip them instead of failing the whole scan.
            let bf = match std::fs::read_to_string(entry.path().join("loop/backing_file")) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let bf = bf.trim();
            // The kernel appends " (deleted)" when the backing file was unlinked
            // while still attached — strip it before comparing the path.
            let bf = bf.strip_suffix(" (deleted)").unwrap_or(bf);
            let got = std::fs::canonicalize(bf).unwrap_or_else(|_| PathBuf::from(bf));
            if got == want {
                return Ok(Some(format!("/dev/{name}")));
            }
        }
        Ok(None)
    }

    /// Fallback to the `losetup -j` binary — the prior behaviour, kept for the
    /// rare host where `/sys/block` is not available.
    fn find_via_losetup(img: &Path) -> Option<String> {
        let out = std::process::Command::new("losetup")
            .args(["-j", &img.to_string_lossy(), "-O", "NAME", "--noheadings"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
    }
}

#[cfg(test)]
mod tests {
    /// A mountpoint with a space is written `\040` in the mount table.
    #[test]
    fn a_mount_field_is_read_as_the_path_it_names() {
        assert_eq!(
            super::unescape_mount_field("/srv/my\\040share"),
            "/srv/my share"
        );
        assert_eq!(super::unescape_mount_field("/srv/plain"), "/srv/plain");
        assert_eq!(super::unescape_mount_field("/a\\134b"), "/a\\b");
        assert_eq!(
            super::unescape_mount_field("/trailing\\04"),
            "/trailing\\04"
        );
    }

    /// A volume removal refuses while a share is still mounted under it —
    /// `remove_dir_all` would recurse into the NAS export.
    #[test]
    fn a_mount_under_the_volume_directory_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let vol = dir.path().join("vols").join("nas");
        std::fs::create_dir_all(vol.join("_data")).unwrap();
        let v = vol.canonicalize().unwrap();
        let data = v.join("_data");
        let mi = format!(
            "22 1 0:21 / /proc rw - proc proc rw\n\
             99 22 0:55 / {} rw - nfs4 nas:/export rw\n",
            data.display().to_string().replace(' ', "\\040")
        );
        assert_eq!(
            super::mounts_under_in(&mi, &vol),
            vec![data.display().to_string()]
        );
        let other = dir.path().join("vols").join("other");
        std::fs::create_dir_all(&other).unwrap();
        assert!(super::mounts_under_in(&mi, &other).is_empty());
        assert!(super::refuse_mounted_under(&other, "other", "").is_ok());
    }

    /// The parallel walk HAS to give the same number as the sequential one — it
    /// is this number that enforces the rootless quota, the only enforcement
    /// rootless has.
    ///
    /// The tree is built to exercise exactly where the two could diverge:
    /// hardlinks seen by DIFFERENT workers (the same inode reachable by several
    /// names spread over distinct subtrees), a DEEP tree (where splitting the
    /// top level parallelises nothing) and a WIDE one (where it does).
    #[test]
    fn the_parallel_walk_gives_exactly_what_the_sequential_one_does() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // wide: 40 sibling subtrees
        for i in 0..40 {
            let d = root.join(format!("wide{i}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f"), vec![b'x'; 4096 + i]).unwrap();
        }
        // deep: a single entry at the top, everything below it
        let mut deep = root.join("deep");
        for i in 0..12 {
            deep = deep.join(format!("n{i}"));
            std::fs::create_dir_all(&deep).unwrap();
            std::fs::write(deep.join("f"), vec![b'y'; 8192]).unwrap();
        }
        // hardlinks: one inode, four names, in different subtrees — the case a
        // wrong merge counts four times.
        let target = root.join("wide0").join("linked");
        std::fs::write(&target, vec![b'z'; 65536]).unwrap();
        for i in 1..4 {
            std::fs::hard_link(&target, root.join(format!("wide{i}")).join("linked")).unwrap();
        }

        let seq = super::dir_usage_parallel(root, 1);
        for t in [2usize, 4, 8] {
            let par = super::dir_usage_parallel(root, t);
            assert_eq!(
                par.bytes, seq.bytes,
                "{t} thread(s) gave a total different from the sequential one"
            );
            assert_eq!(par.unreadable, seq.unreadable, "{t} thread(s)");
        }

        // And the deduplication is REAL, not an accident of the tree being small:
        // the four names are worth a single file.
        let no_link = super::dir_usage_parallel(&root.join("deep"), 8);
        assert!(no_link.bytes > 0);
        assert!(
            seq.bytes < 40 * 4096 + 12 * 8192 + 4 * 65536 + 40 * 4096,
            "the hardlinks were counted more than once"
        );
    }
    use super::*;

    /// `LOOP_SET_CAPACITY` must be the exact `<linux/loop.h>` request number: the
    /// kernel matches it literally, so a wrong value is a silent no-op or EINVAL.
    #[test]
    fn loop_set_capacity_is_the_abi_number() {
        assert_eq!(loopdev::LOOP_SET_CAPACITY, 0x4C07);
    }

    /// Only "the kernel does not know this ioctl" (ENOTTY/EINVAL) may fall back to
    /// the `losetup` binary; a real error (EPERM, ENODEV…) must surface instead of
    /// being masked by a second attempt.
    #[test]
    fn only_unsupported_errnos_fall_back_to_the_binary() {
        use std::io::Error as IoError;
        assert!(loopdev::is_unsupported(&IoError::from_raw_os_error(
            libc::ENOTTY
        )));
        assert!(loopdev::is_unsupported(&IoError::from_raw_os_error(
            libc::EINVAL
        )));
        assert!(!loopdev::is_unsupported(&IoError::from_raw_os_error(
            libc::EPERM
        )));
        assert!(!loopdev::is_unsupported(&IoError::from_raw_os_error(
            libc::ENODEV
        )));
    }

    /// The sysfs scan picks the loop device whose `backing_file` resolves to the
    /// image, ignores non-loop block devices and loop devices with no backing,
    /// strips the kernel's trailing newline and its " (deleted)" marker, and
    /// returns `None` (not an error) when nothing backs the image.
    #[test]
    fn find_in_sysfs_matches_the_backing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("sys/block");

        // The image we are looking for, and a decoy image.
        let img = tmp.path().join("vol.img");
        std::fs::write(&img, b"data").unwrap();
        let other = tmp.path().join("other.img");
        std::fs::write(&other, b"data").unwrap();

        let write_backing = |dev: &str, contents: &str| {
            let d = sys.join(dev).join("loop");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("backing_file"), contents).unwrap();
        };
        // loop0 backs the decoy; loop3 backs our image — written the way sysfs
        // presents it: a trailing newline, plus the " (deleted)" marker the scan
        // must strip before comparing.
        write_backing("loop0", &format!("{}\n", other.display()));
        write_backing("loop3", &format!("{} (deleted)\n", img.display()));
        // A real disk with no `loop/` subdir, and a backing-less loop device —
        // both must be skipped, not error the scan.
        std::fs::create_dir_all(sys.join("sda")).unwrap();
        std::fs::create_dir_all(sys.join("loop7")).unwrap();

        assert_eq!(
            loopdev::find_in_sysfs(&sys, &img).unwrap(),
            Some("/dev/loop3".to_string())
        );

        // An image nothing backs → no device, and NOT an error.
        let unbacked = tmp.path().join("nope.img");
        std::fs::write(&unbacked, b"x").unwrap();
        assert_eq!(loopdev::find_in_sysfs(&sys, &unbacked).unwrap(), None);
    }

    /// A missing `/sys/block` is an `Err` (so `find` can fall back to the binary),
    /// never a silent "no device".
    #[test]
    fn find_in_sysfs_errors_when_sysfs_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does/not/exist");
        assert!(loopdev::find_in_sysfs(&missing, std::path::Path::new("/x.img")).is_err());
    }

    /// A `meta.json` written before this field existed has to keep
    /// deserializing — otherwise every volume on an upgraded host vanishes from
    /// `volumes ls` while its bytes stay on disk, which is exactly the
    /// cross-tenant leak `write_meta`'s own doc-comment warns about.
    #[test]
    fn meta_json_without_labels_still_deserializes() {
        let legacy = r#"{"name":"data","mountpoint":"/x/_data","created_unix":1,"driver":"local"}"#;
        let v: Volume = serde_json::from_str(legacy).unwrap();
        assert_eq!(v.name, "data");
        assert!(v.labels.is_empty() && v.annotations.is_empty());
        // And a volume with no metadata serializes without the keys at all
        // (`skip_serializing_if`), so re-writing a legacy record does not grow it.
        let back = serde_json::to_string(&v).unwrap();
        assert!(!back.contains("labels"), "{back}");
        assert!(!back.contains("annotations"), "{back}");
    }

    /// **The regression guard for the hole this API exists to close.**
    ///
    /// `list` is scoped to the root by design and must STAY that way — it is
    /// what a per-tenant listing is built on. The danger is the other half:
    /// anything that has to account for the whole store (a reclaim sweep, a
    /// usage report) reading `list` and concluding the store holds nothing but
    /// the root. That is not a hypothetical — a tenant's volumes survived every
    /// prune ever run on a real host and were 46 of the 141 GB later removed by
    /// hand.
    ///
    /// So this test asserts BOTH halves: that `list` still does not see a
    /// namespaced volume, and that `list_all` does, with the owner attached. If
    /// someone re-bases a sweep on `list`, the second half stops being true.
    #[test]
    fn list_does_not_see_a_tenants_volume_and_list_all_sees_it_with_the_owner() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let tmp = tmp_dir.path();

        let store = VolumeStore::open(tmp).unwrap();
        store.create("no-owner").unwrap();
        store.scoped("acme").unwrap().create("pgdata").unwrap();
        store.scoped("globex").unwrap().create("pgdata").unwrap();

        // Half 1: the scoped listing stays scoped.
        let root: Vec<String> = store.list().unwrap().into_iter().map(|v| v.name).collect();
        assert_eq!(root, ["no-owner"], "`list` stopped being the root only");

        // Half 2: the whole store is reachable, and each volume knows its owner.
        let mut all: Vec<(String, String)> = store
            .list_all()
            .unwrap()
            .into_iter()
            .map(|o| (o.owner().to_string(), o.volume.name))
            .collect();
        all.sort();
        assert_eq!(
            all,
            [
                ("<none>".to_string(), "no-owner".to_string()),
                ("acme".to_string(), "pgdata".to_string()),
                ("globex".to_string(), "pgdata".to_string()),
            ],
            "an owner was left out of the sweep"
        );

        // And the two `pgdata` are genuinely different volumes on disk — the
        // reason the sweep's identity had to stop being the name.
        let a = store.scoped("acme").unwrap().inspect("pgdata").unwrap();
        let b = store.scoped("globex").unwrap().inspect("pgdata").unwrap();
        assert_ne!(a.mountpoint, b.mountpoint);
    }

    /// The trap this repo has paid for four times (`-v` not persisted, `-p` on a
    /// custom network, extra networks lost on restart, `Container.pod` never
    /// assigned): state needed to RECONSTRUCT the resource must survive every
    /// path that rewrites the record. `create`/`create_with` are idempotent and
    /// re-enter through `inspect`, so ownership stamped by a previous `apply`
    /// must still be there after a re-`apply` — otherwise `stack destroy` would
    /// stop recognizing its own volumes.
    #[test]
    fn labels_survive_a_repeated_create_and_a_set_quota() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let tmp = tmp_dir.path();
        let store = VolumeStore::open(tmp).unwrap();
        store.create("data").unwrap();
        store
            .set_metadata(
                "data",
                &[("delonix.io/stack".into(), Some("web".into()))],
                &[("delonix.io/last-applied".into(), Some("{\"a\":1}".into()))],
            )
            .unwrap();

        // Re-`apply` of the same manifest: `create` short-circuits via `inspect`.
        let again = store.create("data").unwrap();
        assert_eq!(again.labels.get("delonix.io/stack").unwrap(), "web");
        assert_eq!(
            again.annotations.get("delonix.io/last-applied").unwrap(),
            "{\"a\":1}"
        );

        // `create_with` takes a different branch (it also calls `ensure_mounted`).
        let w = store.create_with("data", "local", None, None).unwrap();
        assert_eq!(w.labels.get("delonix.io/stack").unwrap(), "web");

        // A `None` value REMOVES the key — the only way to unstamp a volume that
        // left a stack.
        let cleared = store
            .set_metadata("data", &[("delonix.io/stack".into(), None)], &[])
            .unwrap();
        assert!(cleared.labels.is_empty());
        assert!(
            cleared.annotations.contains_key("delonix.io/last-applied"),
            "removing a label must not touch the annotations"
        );
    }

    #[test]
    fn bind_option_rejects_selinux_and_unknown_ones() {
        // Fail-closed: an unsupported bind option (`:z`/`:Z` SELinux, `:U`,
        // propagation) gives an ERROR instead of being silently ignored.
        let tmp_dir = tempfile::tempdir().unwrap();
        let tmp = tmp_dir.path();
        let store = VolumeStore::open(tmp).unwrap();
        let src = tmp.to_string_lossy();
        assert!(store.resolve_spec(&format!("{src}:/dst:z")).is_err());
        assert!(store.resolve_spec(&format!("{src}:/dst:Z")).is_err());
        assert!(store.resolve_spec(&format!("{src}:/dst:U")).is_err());
        // `ro`/`rw` still work (no regression).
        assert!(store.resolve_spec(&format!("{src}:/dst:ro")).is_ok());
        assert!(store.resolve_spec(&format!("{src}:/dst:rw")).is_ok());
        assert!(store.resolve_spec(&format!("{src}:/dst")).is_ok());
    }

    #[test]
    fn parse_size_units() {
        assert_eq!(parse_size_bytes("1024"), Some(1024));
        assert_eq!(parse_size_bytes("1k"), Some(1024));
        assert_eq!(parse_size_bytes("2m"), Some(2 * 1024 * 1024));
        assert_eq!(parse_size_bytes("1g"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size_bytes("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size_bytes("512mb"), Some(512 * 1024 * 1024));
        assert_eq!(parse_size_bytes("0"), None);
        assert_eq!(parse_size_bytes("abc"), None);
        assert_eq!(parse_size_bytes(""), None);
    }

    /// The alert/above arithmetic, driven off a REAL measurement.
    ///
    /// It used to hardcode `950 bytes written ⇒ 950 bytes used`, which quietly
    /// asserted the apparent-size semantics that `dir_usage` has since been
    /// corrected away from (it now counts allocated blocks, like `du`). Deriving
    /// the quota from the measured usage tests the thing this test is actually
    /// about — the 90 %/100 % thresholds — instead of pinning a filesystem's
    /// block size into an assertion.
    #[test]
    fn quota_state_alerts() {
        let (s, _tmp) = store();
        s.create("qv").unwrap();
        std::fs::write(s.data_dir("qv").join("f"), vec![0u8; 950]).unwrap();
        let used = s.usage("qv");
        assert!(used > 0, "a 950-byte file must occupy blocks");

        // quota chosen so `used` sits at ~95 % of it ⇒ in alert, not above.
        let quota = used * 100 / 95;
        let v = s.set_quota("qv", Some(quota), Some(90), false).unwrap();
        let qs = s.quota_state_checked(&v);
        assert!(
            qs.measured && qs.in_alert && !qs.above_quota,
            "{used}/{quota} (~95%) should be in alert but not above: {qs:?}"
        );

        // grow past the quota
        std::fs::write(s.data_dir("qv").join("g"), vec![0u8; 64 * 1024]).unwrap();
        let qs2 = s.quota_state_checked(&v);
        assert!(
            qs2.above_quota,
            "{}/{quota} should be above the quota",
            s.usage("qv")
        );
    }

    /// BUG regression guard: a hard-quota SHRINK used to decide against
    /// `self.usage(name)` — a BARE byte count that is a LOWER BOUND whenever
    /// some directory could not be read (the rootless sub-uid case this same
    /// file documents extensively). An incomplete measurement that happens to
    /// read as "under quota" must refuse, not approve a shrink that could
    /// truncate data the walk never saw. A complete one is judged normally.
    #[test]
    fn a_shrink_refuses_when_the_usage_walk_could_not_see_everything() {
        let complete_under = Usage {
            bytes: 10,
            unreadable: 0,
        };
        assert!(refuse_shrink_below(complete_under, 100).is_ok());

        let complete_over = Usage {
            bytes: 200,
            unreadable: 0,
        };
        assert!(matches!(
            refuse_shrink_below(complete_over, 100),
            Err(Error::QuotaBelowUsage)
        ));

        // The dangerous case: looks comfortably under quota, but the walk
        // missed a directory — the real total could be anything.
        let incomplete_looks_fine = Usage {
            bytes: 10,
            unreadable: 1,
        };
        assert!(matches!(
            refuse_shrink_below(incomplete_looks_fine, 100),
            Err(Error::UsageUnmeasurable)
        ));
    }

    /// REGRESSION: a file reachable through several hardlinks must be charged
    /// ONCE. Counting it per-name over-reports any tree with heavy linking
    /// (package caches, `node_modules`, deduplicated OCI layers) and trips the
    /// rootless quota on a volume that genuinely holds far less. Reverting the
    /// `(dev, ino)` dedup in `dir_usage_inner` makes this fail.
    #[test]
    fn usage_counts_a_file_with_hardlinks_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let store = VolumeStore::open(base).unwrap();
        store.create("hl").unwrap();
        let data = store.data_dir("hl");

        fs::write(data.join("original"), vec![7u8; 64 * 1024]).unwrap();
        let one_copy = store.usage("hl");
        assert!(one_copy >= 64 * 1024, "expected >=64 KiB, got {one_copy}");

        // Nine extra NAMES for the same inode — zero extra blocks on disk.
        for i in 0..9 {
            fs::hard_link(data.join("original"), data.join(format!("link{i}"))).unwrap();
        }
        let with_links = store.usage("hl");
        assert_eq!(
            with_links, one_copy,
            "10 names for the SAME inode must not count 10 times ({with_links} vs {one_copy})"
        );

        // A genuinely distinct file still adds up (no over-eager dedup).
        fs::write(data.join("other"), vec![3u8; 64 * 1024]).unwrap();
        assert!(
            store.usage("hl") > with_links,
            "a NEW file must still add up"
        );
    }

    /// REGRESSION: a sparse file must count the blocks it actually occupies,
    /// not its nominal length.
    ///
    /// This is not hypothetical for this crate: `apply_loopback` creates the
    /// hard-quota image with `truncate -s <quota>`, which is sparse by
    /// definition — so under the old apparent-size walk an EMPTY volume with a
    /// 100 GB quota reported 100 GB used, in `volumes inspect`, `system df` and
    /// the dashboard alike.
    #[test]
    fn usage_of_sparse_file_counts_blocks_not_nominal_size() {
        use std::io::{Seek, SeekFrom, Write};
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let store = VolumeStore::open(base).unwrap();
        store.create("sp").unwrap();

        const NOMINAL: u64 = 256 * 1024 * 1024; // 256 MiB of apparent size
        let mut f = fs::File::create(store.data_dir("sp").join("sparse.img")).unwrap();
        f.set_len(NOMINAL).unwrap();
        // A single byte at the end — the rest of the file is a hole.
        f.seek(SeekFrom::End(-1)).unwrap();
        f.write_all(&[1u8]).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let apparent = fs::metadata(store.data_dir("sp").join("sparse.img"))
            .unwrap()
            .len();
        assert_eq!(apparent, NOMINAL, "the nominal size must be 256 MiB");

        let used = store.usage("sp");
        // Some test filesystems (tmpfs) have no real holes; if this one does
        // not, the assertion would be meaningless — declare it instead of
        // passing by accident.
        if used >= NOMINAL {
            eprintln!(
                "warning: {} does not support sparse files (used={used}) — assertion skipped",
                base.display()
            );
        } else {
            assert!(
                used < NOMINAL / 100,
                "a 256 MiB sparse file with 1 byte written cannot count {used} bytes"
            );
        }
    }

    #[test]
    fn valid_name_rejects_dot_dot_and_dot() {
        // CRITICAL fixed here: a name made ENTIRELY of the allowed char '.'
        // passed the old charset-only check. `register_external`'s caller
        // (kind: ShareVolume) joins the name onto `<parent>/shares/<name>` —
        // ".." resolves to the PARENT's own data dir, ".": to the "shares"
        // dir containing every sibling tenant. Both must be rejected.
        assert!(!VolumeStore::valid_name(".."));
        assert!(!VolumeStore::valid_name("."));
        assert!(!VolumeStore::valid_name("-x"));
        assert!(!VolumeStore::valid_name("a..b"));
        assert!(!VolumeStore::valid_name(""));
        // legitimate names with an internal dot still work.
        assert!(VolumeStore::valid_name("my.vol_02"));
        assert!(VolumeStore::valid_name("tenant-a"));
    }

    #[test]
    fn register_external_rejects_dot_dot_name() {
        let (s, tmp) = store();
        let dir = tmp.path();
        let external = dir.join("shares").join("..");
        let err = s
            .register_external("..", &external, None, None, None)
            .unwrap_err();
        assert!(format!("{err}").contains("invalid volume name"));
    }

    #[test]
    fn register_external_points_outside_and_is_idempotent() {
        let (s, tmp) = store();
        let dir = tmp.path();
        let external = dir.join("shares").join("tenant-a");
        let v = s
            .register_external("share-a", &external, Some(1000), Some(80), Some("nas"))
            .unwrap();
        assert_eq!(v.mountpoint, external.to_string_lossy());
        assert!(
            external.exists(),
            "the external mountpoint should have been created"
        );
        // Re-registering (a `ShareVolume` re-`apply`) updates quota in place,
        // does not error, and keeps pointing at the SAME external path.
        let v2 = s
            .register_external("share-a", &external, Some(2000), Some(90), None)
            .unwrap();
        assert_eq!(v2.quota_bytes, Some(2000));
        assert_eq!(v2.mountpoint, external.to_string_lossy());

        // usage_at/quota_state_at_checked measure the EXTERNAL path directly.
        // Derived from the real measurement, not a fixed apparent number — see
        // the note in `quota_state_alerts` on why the absolute value stopped
        // being a legitimate assertion once `dir_usage` began counting blocks.
        std::fs::write(external.join("f"), vec![0u8; 1900]).unwrap();
        let used = s.usage_at(&external);
        assert!(used > 0, "the external path must be measurable");
        let quota = used * 100 / 95;
        let qs = s.quota_state_at_checked(&external, Some(quota), Some(90));
        assert!(
            qs.measured && qs.in_alert && !qs.above_quota,
            "{used}/{quota} (~95%) should be in alert but not above: {qs:?}"
        );

        // `remove` deletes ONLY this store's own bookkeeping dir — the
        // external data (the shared Storage's real subdirectory) survives.
        s.remove("share-a").unwrap();
        assert!(
            external.exists(),
            "remove() must never touch an external mountpoint"
        );
    }

    fn store() -> (VolumeStore, tempfile::TempDir) {
        let base = tempfile::tempdir().unwrap();
        (VolumeStore::open(base.path()).unwrap(), base)
    }

    /// Rewrites a volume's record the way a `system snapshot restore` from
    /// `previous` would have: the `mountpoint` of the node the archive came
    /// from, absolute, pointing outside this root.
    fn record_from_another_root(
        vs: &VolumeStore,
        name: &str,
        previous: &std::path::Path,
    ) -> String {
        let foreign = previous.join("volumes").join(name).join("_data");
        let mut vol = vs.inspect(name).unwrap();
        vol.mountpoint = foreign.to_string_lossy().into_owned();
        super::write_meta(&vs.volume_dir(name).join("meta.json"), &vol).unwrap();
        vol.mountpoint
    }

    /// A node snapshot restored into ANOTHER state root puts back a `meta.json`
    /// whose `mountpoint` belongs to the source node, and the restore then
    /// refuses to put the volume's data anywhere — measured 2026-12-05 on a
    /// fresh root: every state file went back and every volume's data was left
    /// behind, with the archive's own `Manifest` documenting a restore
    /// elsewhere as legitimate. Without the rebase this test fails on the
    /// first assertion.
    #[test]
    fn a_managed_volume_from_another_root_is_repointed_at_this_one() {
        let (vs, base) = store();
        let previous = tempfile::tempdir().unwrap();
        vs.create("data").unwrap();
        let foreign = record_from_another_root(&vs, "data", previous.path());
        assert_eq!(vs.inspect("data").unwrap().mountpoint, foreign);

        assert!(vs.rebase_managed_data_dir("data", previous.path()).unwrap());

        let own = vs.volume_dir("data").join("_data");
        assert_eq!(
            vs.inspect("data").unwrap().mountpoint,
            own.to_string_lossy().into_owned(),
            "the record must name THIS root after the rebase"
        );
        assert!(
            own.is_dir(),
            "the data directory has to exist before the unpack clears it"
        );
        assert!(
            own.starts_with(base.path()),
            "and it has to be under this root"
        );
    }

    /// The same-root restore, which is the common case: nothing to repoint, and
    /// the method must say so rather than rewrite the record for nothing.
    #[test]
    fn a_volume_already_under_this_root_is_left_alone() {
        let (vs, _base) = store();
        let other = tempfile::tempdir().unwrap();
        let v = vs.create("data").unwrap();
        assert!(!vs.rebase_managed_data_dir("data", other.path()).unwrap());
        assert_eq!(vs.inspect("data").unwrap().mountpoint, v.mountpoint);
    }

    /// The property the rebase must NOT break. A volume whose data is somewhere
    /// else on purpose — an external share, a child volume carved out of
    /// another, a network mount, or a path an archive was edited to name — is
    /// not this store's to move: the record stays, and the caller's guard goes
    /// on refusing to clear a directory that is not the volume's own `_data`.
    #[test]
    fn a_volume_whose_data_lives_elsewhere_is_never_moved() {
        let (vs, _base) = store();
        let previous = tempfile::tempdir().unwrap();
        let share = tempfile::tempdir().unwrap();
        vs.create("data").unwrap();
        let mut vol = vs.inspect("data").unwrap();
        vol.mountpoint = share.path().to_string_lossy().into_owned();
        super::write_meta(&vs.volume_dir("data").join("meta.json"), &vol).unwrap();

        assert!(!vs.rebase_managed_data_dir("data", previous.path()).unwrap());
        assert_eq!(
            vs.inspect("data").unwrap().mountpoint,
            share.path().to_string_lossy().into_owned()
        );
    }

    #[test]
    fn create_list_inspect_remove() {
        let (vs, _tmp) = store();
        let v = vs.create("data").unwrap();
        assert!(v.mountpoint.ends_with("/data/_data"));
        assert_eq!(vs.list().unwrap().len(), 1);
        assert_eq!(vs.inspect("data").unwrap().name, "data");
        vs.remove("data").unwrap();
        assert!(vs.inspect("data").is_err());
    }

    #[test]
    fn create_with_driver_idempotent_and_meta_on_disk() {
        let (vs, tmp) = store();
        let base = tmp.path();
        // create with explicit `local` driver
        let v = vs.create_with("app_data", "local", None, None).unwrap();
        assert_eq!(v.driver, "local");
        // meta.json must exist on disk
        assert!(base.join("volumes/app_data/meta.json").exists());
        // idempotent: re-creating returns the existing one without error
        let v2 = vs.create_with("app_data", "local", None, None).unwrap();
        assert_eq!(v2.name, "app_data");
        assert_eq!(vs.list().unwrap().len(), 1);
        // invalid name → Error::InvalidName
        assert!(matches!(
            vs.create_with("bad name!", "local", None, None),
            Err(Error::InvalidName(_))
        ));
        // nfs without device → Error::MissingDevice
        assert!(matches!(
            vs.create_with("nas", "nfs", None, None),
            Err(Error::MissingDevice(_))
        ));
    }

    #[test]
    fn resolve_named_volume_creates_it() {
        let (vs, _tmp) = store();
        let m = vs.resolve_spec("cache:/var/cache").unwrap();
        assert!(m.source.ends_with("/cache/_data"));
        assert_eq!(m.target, "/var/cache");
        assert!(!m.readonly);
        assert_eq!(vs.inspect("cache").unwrap().name, "cache");
    }

    #[test]
    fn resolve_bind_readonly() {
        let (vs, tmp) = store();
        let base = tmp.path();
        let host = base.join("hostdir");
        fs::create_dir_all(&host).unwrap();
        let spec = format!("{}:/mnt:ro", host.display());
        let m = vs.resolve_spec(&spec).unwrap();
        assert_eq!(m.target, "/mnt");
        assert!(m.readonly);
    }

    #[test]
    fn rejects_relative_target_and_bad_spec() {
        let (vs, _tmp) = store();
        assert!(vs.resolve_spec("data:relative").is_err());
        assert!(vs.resolve_spec("oneword").is_err());
    }

    #[test]
    fn snapshot_names_reject_traversal() {
        assert!(safe_snapshot_name("pre-upgrade-1"));
        assert!(safe_snapshot_name("2026.07.06_0300"));
        for bad in ["", "../x", "a/b", ".hidden", "a b", &"x".repeat(129)] {
            assert!(!safe_snapshot_name(bad), "accepted '{bad}'");
        }
    }

    #[test]
    fn snapshot_paths_and_listing() {
        let (vs, _tmp) = store();
        vs.create("v1").unwrap();
        // validated path + non-existent ones list empty
        assert!(vs.snapshot_path("v1", "../evil").is_err());
        assert_eq!(vs.list_snapshots("v1").unwrap().len(), 0);
        // a "made" snapshot (file in place) appears in the listing
        let p = vs.snapshot_path("v1", "s1").unwrap();
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"tar").unwrap();
        let ls = vs.list_snapshots("v1").unwrap();
        assert_eq!(ls.len(), 1);
        assert_eq!(ls[0].0, "s1");
        assert_eq!(ls[0].1, 3);
        // remove
        vs.remove_snapshot("v1", "s1").unwrap();
        assert!(vs.remove_snapshot("v1", "s1").is_err());
    }

    #[test]
    fn create_snapshot_runs_the_injected_pack_at_the_derived_path() {
        let (vs, _tmp) = store();
        let v = vs.create("v1").unwrap();
        // The injected pack records the (data, tarball) it was handed and writes
        // a byte there, standing in for the real tar the CLI runs in a userns.
        let seen = std::cell::RefCell::new(None);
        let got = vs
            .create_snapshot("v1", "nightly", &|data, tarball| {
                *seen.borrow_mut() = Some((data.to_path_buf(), tarball.to_path_buf()));
                std::fs::create_dir_all(tarball.parent().unwrap()).unwrap();
                std::fs::write(tarball, b"snap").unwrap();
                Ok(())
            })
            .unwrap();
        // It packs the volume's data dir into the validated `<vol>/_snapshots/..` path.
        let (data, tarball) = seen.into_inner().unwrap();
        assert_eq!(data, std::path::Path::new(&v.mountpoint));
        assert_eq!(tarball, got);
        assert_eq!(got, vs.snapshot_path("v1", "nightly").unwrap());
        // And the result is visible to the listing, like any snapshot.
        assert_eq!(vs.list_snapshots("v1").unwrap()[0].0, "nightly");
        // An unknown volume is an error BEFORE the pack ever runs.
        assert!(vs.create_snapshot("ghost", "x", &|_, _| Ok(())).is_err());
        // An unsafe name is refused by `snapshot_path`.
        assert!(vs.create_snapshot("v1", "../evil", &|_, _| Ok(())).is_err());
    }

    /// REGRESSION (silent overflow): the alert arithmetic must hold for quotas
    /// anywhere in the range `parse_size_bytes` actually accepts.
    ///
    /// `used * 100 >= q * pct` overflows `u64` on the right-hand side for any
    /// quota above ~182 PB at the default 90 % — and `1024t` (1.15 EB) is a
    /// value this crate explicitly parses (see the test right below). Release
    /// builds have `overflow-checks` off, so the product wrapped and the verdict
    /// came out arbitrary; debug builds panicked. Restoring the `u64`
    /// multiplication makes this test fail (panic in debug, wrong answer in
    /// release).
    #[test]
    fn quota_does_not_overflow_on_enormous_quotas() {
        // The largest quota `parse_size_bytes` accepts in this form.
        let huge = parse_size_bytes("1024t").expect("1024t must still parse");
        // Empty: neither in alert nor above.
        assert_eq!(quota_state_of(0, Some(huge), Some(90)), (false, false));
        // Half the quota: far from the 90% alert.
        assert_eq!(
            quota_state_of(huge / 2, Some(huge), Some(90)),
            (false, false)
        );
        // 95%: in alert, but not above.
        let at_95 = (huge as u128 * 95 / 100) as u64;
        assert_eq!(quota_state_of(at_95, Some(huge), Some(90)), (true, false));
        // Exactly at the quota: alert AND above.
        assert_eq!(quota_state_of(huge, Some(huge), Some(90)), (true, true));
        // The absolute extreme of the type, so no corner is left uncovered.
        assert_eq!(
            quota_state_of(u64::MAX, Some(u64::MAX), Some(100)),
            (true, true)
        );

        // Small quotas stay exact (the fix must not lose precision where the
        // old behavior was correct).
        assert_eq!(quota_state_of(899, Some(1000), Some(90)), (false, false));
        assert_eq!(quota_state_of(900, Some(1000), Some(90)), (true, false));
        assert_eq!(quota_state_of(1000, Some(1000), Some(90)), (true, true));
    }

    /// `alert_pct` is a `u8`: nothing stopped a 200, which meant "warn at twice
    /// the quota" — a warning that only fires after the limit has already blown,
    /// i.e. the opposite of an early warning.
    #[test]
    fn alert_pct_above_100_is_treated_as_100() {
        // With 200 and no clamp, 900/1000 would give no alert at all (900*100 <
        // 1000*200) and the alert would only arrive at 2000 — after `above_quota`.
        assert_eq!(quota_state_of(999, Some(1000), Some(200)), (false, false));
        assert_eq!(quota_state_of(1000, Some(1000), Some(200)), (true, true));
        // The alert can never land AFTER being above the quota.
        for pct in [0u8, 50, 90, 100, 150, 255] {
            let (warn, over) = quota_state_of(1000, Some(1000), Some(pct));
            assert!(
                warn || !over,
                "pct={pct}: above the quota without being in alert is incoherent"
            );
        }
    }

    /// A quota that overflows `u64` is an ERROR, never a silent saturation to
    /// `u64::MAX` — which reads as "quota set" but means "no quota at all".
    #[test]
    fn parse_size_bytes_rejects_overflow_instead_of_saturating() {
        assert_eq!(parse_size_bytes("99999999999t"), None);
        assert_eq!(parse_size_bytes("18446744073709551616"), None);
        // The largest sane values still parse (no over-eager rejection).
        assert_eq!(parse_size_bytes("1024t"), Some(1024 * 1024u64.pow(4)));
        assert_eq!(parse_size_bytes("2g"), Some(2 * 1024 * 1024 * 1024));
    }

    /// An unreadable subtree must be reported as INCOMPLETE, never as 0 bytes
    /// (see `Usage`): 0 is indistinguishable from an empty volume, and that is
    /// what made a rootless quota unable to ever fire.
    #[test]
    fn usage_marks_unreadable_subtree_instead_of_returning_zero() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let store = VolumeStore::open(base).unwrap();
        store.create("v1").unwrap();
        let data = store.data_dir("v1");
        let hidden = data.join("hidden");
        fs::create_dir_all(&hidden).unwrap();
        fs::write(hidden.join("f"), vec![7u8; 4096]).unwrap();
        fs::write(data.join("visible"), vec![1u8; 100]).unwrap();

        let before = store.usage_checked("v1");
        assert!(before.is_complete(), "everything readable: {before:?}");
        // Allocated blocks, not apparent size (see `dir_usage`): 4096+100 bytes
        // of content occupy AT LEAST that on disk, typically more because of
        // padding up to the block. Pinning the exact number would re-encode the
        // filesystem's block size into the test.
        assert!(
            before.bytes >= 4196,
            "expected at least the content (4196), got {}",
            before.bytes
        );
        let all_readable = before.bytes;

        // Make the subtree unreadable — the rootless subuid case, reproduced
        // without needing subuids.
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
        let after = store.usage_checked("v1");
        // Root ignores the mode bits — skip the assertion there, keep it honest.
        if !after.is_complete() {
            assert_eq!(after.unreadable, 1);
            assert!(
                after.bytes > 0 && after.bytes < all_readable,
                "only what was readable counts: {} (readable total was {all_readable})",
                after.bytes
            );
            let qs = quota_state_checked_of(after, Some(50), Some(90));
            assert!(!qs.measured, "unmeasured must be 'unknown'");
            assert!(
                !qs.above_quota,
                "and never claim 'above' nor 'within' the quota"
            );
        }
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The cross-tenant leak: a `remove` that CANNOT delete the data must leave
    /// the volume fully intact — never unlink `meta.json` first and orphan the
    /// bytes, because the name then frees up and the next `create` of it hands
    /// the previous owner's data to someone else.
    #[test]
    fn remove_that_fails_does_not_delete_the_meta_nor_orphan_the_data() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let store = VolumeStore::open(base).unwrap();
        store.create("v1").unwrap();
        let data = store.data_dir("v1");
        let inner = data.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("secret"), b"tenant-a").unwrap();
        // `_data` itself unreadable → the recursive delete cannot finish.
        fs::set_permissions(&data, fs::Permissions::from_mode(0o000)).unwrap();

        let res = store.remove("v1");
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
        if res.is_err() {
            // The invariant that matters: the record survived the failure.
            assert!(
                store.meta_path("v1").exists(),
                "meta.json was deleted on a FAILED removal — this is the bug"
            );
            assert!(
                store.inspect("v1").is_ok(),
                "the volume must remain visible"
            );
            assert!(
                store.list().unwrap().iter().any(|v| v.name == "v1"),
                "and stay in `ls`, so there are no invisible orphaned data"
            );
            assert_eq!(
                fs::read(inner.join("secret")).unwrap(),
                b"tenant-a",
                "the owner's data is still there"
            );
        }
    }

    /// The happy path still removes everything, and the injected `rmtree` hook
    /// is what gets a chance at a tree the plain `fs` path cannot unlink.
    #[test]
    fn remove_deletes_everything_and_calls_the_injected_rmtree() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let store = VolumeStore::open(base).unwrap();
        store.create("v1").unwrap();
        fs::write(store.data_dir("v1").join("f"), b"x").unwrap();

        let called = std::cell::Cell::new(0usize);
        let hook = |_: &std::path::Path| called.set(called.get() + 1);
        store.remove_with("v1", Some(&hook)).unwrap();

        assert!(
            !store.volume_dir("v1").exists(),
            "the volume must disappear"
        );
        assert!(store.inspect("v1").is_err());
        assert!(called.get() >= 1, "the injected rmtree must be attempted");
        // Removing what is already gone is an error (docker parity), not a panic.
        assert!(store.remove("v1").is_err());
    }

    /// A `ShareVolume`'s EXTERNAL data must survive un-registering it — only
    /// this store's own bookkeeping dir goes away.
    #[test]
    fn remove_of_external_volume_preserves_the_shared_data() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let store = VolumeStore::open(base).unwrap();
        let shared = base.join("nas").join("shares").join("tenant-a");
        store
            .register_external("tenant-a", &shared, Some(1024), Some(90), Some("nas"))
            .unwrap();
        fs::write(shared.join("data"), b"nas-payload").unwrap();

        store.remove("tenant-a").unwrap();
        assert!(store.inspect("tenant-a").is_err(), "the record goes away");
        assert_eq!(
            fs::read(shared.join("data")).unwrap(),
            b"nas-payload",
            "the NAS data NEVER leaves via an `rm` of a share"
        );
    }

    /// A store with `db` in the root and in `team-a`, and `only-root` in the root.
    fn two_namespaces() -> (tempfile::TempDir, VolumeStore) {
        let tmp = tempfile::tempdir().unwrap();
        let store = VolumeStore::open(tmp.path()).unwrap();
        store.create("db").unwrap();
        store.create("only-root").unwrap();
        store.scoped("team-a").unwrap().create("db").unwrap();
        (tmp, store)
    }

    #[test]
    fn a_workloads_own_namespace_wins_over_the_root() {
        let (_tmp, store) = two_namespaces();
        let own = store.scoped("team-a").unwrap().inspect("db").unwrap();
        let root = store.inspect("db").unwrap();
        let source = |ns: &str, spec: &str| store.resolve_spec_in(spec, ns).unwrap().source;
        assert_eq!(source("team-a", "db:/data"), own.mountpoint);
        // Another namespace has none of its own, and the CLI keeps the fallback.
        assert_eq!(source("team-b", "db:/data"), root.mountpoint);
        assert_eq!(source("default", "db:/data"), root.mountpoint);
        // `default` twice: nothing tells which one was meant.
        store.scoped("default").unwrap().create("db").unwrap();
        for ns in ["", "default"] {
            // An empty namespace never had a sub-tree of its own to look in.
            let got = store.resolve_spec_in("db:/data", ns);
            assert_eq!(got.is_err(), ns == "default", "{ns:?}: {got:?}");
        }
        assert_eq!(source("team-a", "db:/data"), own.mountpoint);
    }

    #[test]
    fn through_the_node_api_a_namespace_mounts_only_what_is_its_own() {
        let (_tmp, store) = two_namespaces();
        let own = store.scoped("team-a").unwrap().inspect("db").unwrap();
        let got = store.resolve_spec_own("db:/data:ro", "team-a").unwrap();
        assert_eq!((got.source, got.readonly), (own.mountpoint, true));
        for (ns, name) in [("team-a", "only-root"), ("team-a", "new"), ("team-b", "db")] {
            let err = store
                .resolve_spec_own(&format!("{name}:/data"), ns)
                .unwrap_err();
            assert!(matches!(err, Error::NoSuchVolume(_)), "{ns}/{name}: {err}");
        }
        // Refused, and nothing was made on the way.
        assert_eq!(store.namespaces(), ["team-a"]);
        assert_eq!(store.list().unwrap().len(), 2);
        // `default` is the root, creation on demand included.
        store
            .resolve_spec_own("only-root:/data", "default")
            .unwrap();
        store.resolve_spec_own("new:/data", "").unwrap();
        assert!(store.inspect("new").is_ok());
        // A host path is the admission policy's to judge, not this rule's.
        assert!(store.resolve_spec_own("/tmp:/data", "team-a").is_ok());
    }

    #[test]
    fn a_namespace_that_is_a_path_is_refused_and_asking_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = VolumeStore::open(tmp.path()).unwrap();
        for bad in ["", "..", "../..", "a/b", "/etc", "*", "-a", ".a"] {
            for got in [
                store.scoped(bad).err(),
                VolumeStore::open_scoped(tmp.path(), bad).err(),
            ] {
                assert!(
                    matches!(got, Some(Error::InvalidNamespace(_))),
                    "{bad:?}: {got:?}"
                );
            }
        }
        let empty = store.scoped("team-a").unwrap();
        assert!(empty.list().unwrap().is_empty());
        assert!(empty.inspect("db").is_err());
        assert!(!tmp.path().join("volumes/.ns").exists());
        empty.create("db").unwrap();
        assert_eq!(store.namespaces(), ["team-a"]);
    }

    #[test]
    fn a_namespaces_volume_is_repointed_to_the_same_namespace_only() {
        let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let made = VolumeStore::open_scoped(old.path(), "team-a").unwrap();
        made.create("db").unwrap();
        // What a restore does: the record comes back, naming the old directory.
        let bring = |ns: &str| {
            let store = VolumeStore::open_scoped(new.path(), ns).unwrap();
            fs::create_dir_all(store.volume_dir("db")).unwrap();
            fs::copy(made.meta_path("db"), store.meta_path("db")).unwrap();
            store
        };
        let same = bring("team-a");
        assert!(same.rebase_managed_data_dir("db", old.path()).unwrap());
        let own = same.volume_dir("db").join("_data");
        assert_eq!(Path::new(&same.inspect("db").unwrap().mountpoint), own);
        assert!(!bring("team-b")
            .rebase_managed_data_dir("db", old.path())
            .unwrap());
    }
}
