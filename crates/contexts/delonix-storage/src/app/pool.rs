//! The port a storage-pool driver implements (ADR-0067 D1), and its types.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::allowlist::Entry;
use crate::ownership::Owner;
use crate::{Error, Result};

/// A pool as a driver sees it: its name and the administrator's entry. A
/// driver never receives anything a manifest wrote beyond a volume's name
/// and size.
#[derive(Debug, Clone, Copy)]
pub struct PoolRef<'a> {
    pub name: &'a str,
    pub entry: &'a Entry,
}

/// What a probe found. **Three values**: a listing obtained without the
/// privilege to list is `Undetermined`, never `Available` with nothing in it
/// (ADR-0067 D3.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PoolProbe {
    Available,
    /// The pool cannot be used, and the driver knows why.
    Unavailable {
        missing: String,
        remedy: String,
    },
    /// The driver could not find out.
    Undetermined {
        reason: String,
        remedy: String,
    },
}

impl PoolProbe {
    /// The word a listing shows.
    pub fn label(&self) -> &'static str {
        match self {
            PoolProbe::Available => "AVAILABLE",
            PoolProbe::Unavailable { .. } => "UNAVAILABLE",
            PoolProbe::Undetermined { .. } => "UNKNOWN",
        }
    }
}

/// What an operation needs on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    /// The engine's own process does it.
    Unprivileged,
    /// A delegation the administrator grants once (`zfs allow`), named here.
    Delegated(&'static str),
    /// It crosses into the privileged helper.
    Helper,
}

/// The operations of the port, for [`StoragePoolDriver::required`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolOp {
    Probe,
    Allocate(VolumeShape),
    Release,
    Usage,
}

/// The two things a pool hands out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeShape {
    /// A mounted directory — a container volume.
    Filesystem,
    /// A raw device or disk file — a VM disk.
    Block,
}

impl VolumeShape {
    pub fn label(self) -> &'static str {
        match self {
            VolumeShape::Filesystem => "filesystem",
            VolumeShape::Block => "block",
        }
    }

    /// The shape a label names.
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "filesystem" => Some(VolumeShape::Filesystem),
            "block" => Some(VolumeShape::Block),
            _ => None,
        }
    }
}

/// Is `name` a volume name a pool can hold? ASCII letters, digits, `.`, `_`
/// and `-`, starting with a letter or digit, no `..`, at most 63 bytes.
///
/// A pool volume's name becomes one path component under the pool, an LVM
/// logical volume name and a ZFS dataset component, so it is held to what all
/// three accept — and a leading `-` can never be read as an option by a tool.
pub fn valid_volume_name(name: &str) -> bool {
    let Some(first) = name.chars().next() else {
        return false;
    };
    name.len() <= 63
        && first.is_ascii_alphanumeric()
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Is `ns` a namespace a volume can be created in? The alphabet of a VM's
/// namespace: ASCII letters, digits, `.`, `_` and `-`, at most 64 bytes, not
/// starting with `-` or `.`, and no `..`. It becomes a directory name.
pub fn valid_namespace(ns: &str) -> bool {
    !ns.is_empty()
        && ns.len() <= 64
        && !ns.starts_with(['-', '.'])
        && !ns.contains("..")
        && ns
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Which volume: its namespace and its name (ADR-0155 D3).
///
/// Every driver receives one, never a bare name: a name alone is the same in
/// two namespaces, and a pool that looked its objects up by it would open one
/// namespace's data for another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeId {
    namespace: Option<String>,
    name: String,
}

impl VolumeId {
    /// `None`, `""` and `default` are the node's unscoped root.
    pub fn new(namespace: Option<&str>, name: &str) -> Self {
        Self {
            namespace: namespace
                .filter(|ns| !matches!(*ns, "" | "default"))
                .map(str::to_string),
            name: name.to_string(),
        }
    }

    /// `None` for a volume of the unscoped root.
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Refuses a name or a namespace that is not in its alphabet.
    pub fn check(&self) -> Result<()> {
        if let Some(ns) = self.namespace().filter(|ns| !valid_namespace(ns)) {
            return Err(Error::InvalidPoolRequest(format!(
                "'{ns}' is not a namespace a volume can be in"
            )));
        }
        if !valid_volume_name(&self.name) {
            return Err(Error::InvalidPoolRequest(format!(
                "'{}' is not a volume name a pool can hold",
                self.name
            )));
        }
        Ok(())
    }

    /// What the pool calls the object. A volume of the root keeps its name; any
    /// other is a digest, because `<namespace>` and `<name>` may both hold every
    /// separator a backend accepts, so joining them is ambiguous.
    pub fn object(&self) -> String {
        use sha2::{Digest, Sha256};
        use std::fmt::Write;
        if self.namespace.is_none() {
            return self.name.clone();
        }
        let digest = Sha256::digest(self.to_string().as_bytes());
        digest[..16]
            .iter()
            .fold(String::from("n-"), |mut out, byte| {
                let _ = write!(out, "{byte:02x}");
                out
            })
    }
}

/// `<namespace>/<name>`, or the name in the root: what the stamp on the object
/// says. A name holds no `/`, so a root volume never reads as a namespaced one,
/// whatever it is called.
impl std::fmt::Display for VolumeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.namespace {
            Some(ns) => write!(f, "{ns}/{}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// One volume asked of a pool.
#[derive(Debug, Clone)]
pub struct VolumeRequest {
    pub volume: VolumeId,
    pub shape: VolumeShape,
    pub size_bytes: u64,
}

/// What the driver handed out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allocation {
    pub pool: String,
    /// The volume as its stamp names it ([`VolumeId`]'s `Display`).
    pub volume: String,
    pub shape: VolumeShape,
    /// `Filesystem`: the directory a container mounts. `Block`: the device or file.
    pub path: PathBuf,
    /// The driver found the object already there, stamped for this owner, and
    /// took it back instead of making a second (ADR-0067 D5).
    pub adopted: bool,
}

/// How full the pool is. `None` is «not measured», never zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolUsage {
    pub capacity_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    /// A thin pool's metadata, which fills separately from its data.
    pub metadata_pct: Option<u8>,
}

impl PoolUsage {
    /// Used space as a percentage of capacity, rounded up.
    pub fn used_pct(&self) -> Option<u8> {
        let (cap, used) = (self.capacity_bytes?, self.used_bytes?);
        if cap == 0 {
            return None;
        }
        Some((used.saturating_mul(100).div_ceil(cap)).min(100) as u8)
    }
}

/// A storage-pool backend.
///
/// Pool creation and destruction are **not** here: they are the
/// administrator's, done at a terminal, never by the engine on a manifest's
/// word (ADR-0067 D3.3, D5).
pub trait StoragePoolDriver: Send + Sync {
    /// `dir`, `btrfs`, `zfs`, `lvm-thin`.
    fn id(&self) -> &'static str;

    /// Tools, module, privilege and health. Never writes.
    fn probe(&self, pool: &PoolRef) -> PoolProbe;

    /// What `op` needs on this host.
    fn required(&self, op: PoolOp) -> Privilege;

    /// Makes the volume, or takes back one already stamped for `owner`. An
    /// object with that name and no stamp of this owner is refused, never
    /// adopted by name. A shape the driver does not serve is refused by name.
    fn allocate(&self, pool: &PoolRef, req: &VolumeRequest, owner: &Owner) -> Result<Allocation>;

    /// Destroys a volume this owner's stamp is on: the data first, the stamp
    /// last. One that is already gone is `Ok`; one without the stamp is refused.
    fn release(&self, pool: &PoolRef, volume: &VolumeId, owner: &Owner) -> Result<()>;

    /// Capacity and use.
    fn usage(&self, pool: &PoolRef) -> PoolUsage;
}

#[cfg(test)]
mod tests {
    use super::{valid_namespace, valid_volume_name, PoolUsage, VolumeId, VolumeShape};

    #[test]
    fn a_volume_name_is_one_safe_component_for_every_backend() {
        for ok in ["db", "Db-1", "a.b_c", "0"] {
            assert!(valid_volume_name(ok), "{ok}");
        }
        for bad in [
            "",
            "-x",
            ".x",
            "_x",
            "a/b",
            "a..b",
            "a b",
            "a\0",
            &"x".repeat(64),
        ] {
            assert!(!valid_volume_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_shape_reads_back_its_label() {
        for s in [VolumeShape::Filesystem, VolumeShape::Block] {
            assert_eq!(VolumeShape::parse(s.label()), Some(s));
        }
        assert_eq!(VolumeShape::parse("raw"), None);
    }

    #[test]
    fn used_pct_rounds_up_and_refuses_to_guess() {
        let u = |cap, used| PoolUsage {
            capacity_bytes: cap,
            used_bytes: used,
            metadata_pct: None,
        };
        assert_eq!(u(Some(1000), Some(949)).used_pct(), Some(95));
        assert_eq!(u(Some(1000), Some(0)).used_pct(), Some(0));
        assert_eq!(u(Some(1000), Some(5000)).used_pct(), Some(100));
        assert_eq!(u(None, Some(1)).used_pct(), None);
        assert_eq!(u(Some(0), Some(0)).used_pct(), None);
    }

    #[test]
    fn a_volume_of_the_root_keeps_its_name_and_a_namespaced_one_gets_a_digest() {
        for root in [None, Some(""), Some("default")] {
            let id = VolumeId::new(root, "data");
            assert_eq!(id.namespace(), None);
            assert_eq!(
                (id.object(), id.to_string()),
                ("data".into(), "data".into())
            );
        }
        let a = VolumeId::new(Some("team-a"), "data");
        assert_eq!(a.to_string(), "team-a/data");
        // Pinned: changing it would orphan every object already made.
        assert_eq!(a.object(), "n-2c12b80ab28a3e31754ca6c7fc820616");
        assert!(valid_volume_name(&a.object()));
        assert_ne!(a.object(), VolumeId::new(Some("team-b"), "data").object());
        // Joined with any legal separator these two would be one object.
        assert_ne!(
            VolumeId::new(Some("a.b"), "c").object(),
            VolumeId::new(Some("a"), "b.c").object()
        );
        // A root volume called like the digest is still another volume.
        assert_ne!(VolumeId::new(None, &a.object()), a);
        assert_ne!(VolumeId::new(None, &a.object()).to_string(), a.to_string());
    }

    #[test]
    fn a_namespace_that_is_not_one_is_refused() {
        for bad in [
            "",
            "..",
            "a/b",
            "*",
            "-a",
            ".a",
            "a..b",
            "a b",
            &"n".repeat(65),
        ] {
            assert!(!valid_namespace(bad), "{bad}");
        }
        for bad in ["..", "a/b", "*", "-a", ".a"] {
            assert!(VolumeId::new(Some(bad), "data").check().is_err(), "{bad}");
        }
        for ok in ["team-a", "p_1", "org.project", &"n".repeat(64)] {
            assert!(VolumeId::new(Some(ok), "data").check().is_ok(), "{ok}");
        }
        assert!(VolumeId::new(Some("team-a"), "../x").check().is_err());
    }
}
