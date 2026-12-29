//! The `cephfs` storage pool driver (ADR-0081): filesystem volumes backed by
//! CephFS subvolumes.
//!
//! A pool is a CephFS file system the administrator declared (`cephFs`). A
//! filesystem volume is a subvolume made with `ceph fs subvolume create`,
//! stamped with subvolume metadata so it is adopted or released by its stamp
//! and never by its name alone, mounted under the helper's fixed root and
//! handed to a container as a directory — the same shape the dir/btrfs/zfs
//! drivers hand out.
//!
//! Reading the pool needs a readable cephx keyring, run in the engine's own
//! process. Making a subvolume and mounting it is root, so those go through
//! the helper.

use std::path::PathBuf;
use std::sync::Arc;

use delonix_storage::exec::Run;
use delonix_storage::mounts::{self, mountpoint};
use delonix_storage::ownership::Owner;
use delonix_storage::pool::{
    Allocation, PoolOp, PoolProbe, PoolRef, PoolUsage, Privilege, StoragePoolDriver, VolumeId,
    VolumeRequest, VolumeShape,
};
use delonix_storage::{Error, Result};

use crate::ceph::{self, Answer, CephCtx, MetaStamp, META_OWNER, META_POOL, META_VOLUME};

/// The driver's id in the allowlist.
pub const ID: &str = "cephfs";

/// The CephFS driver. `mount_root` is the helper's fixed root under which every
/// subvolume appears — a request never decides where a filesystem is mounted.
pub struct CephFsDriver {
    run: Arc<dyn Run>,
    mount_root: PathBuf,
}

impl CephFsDriver {
    pub fn new(run: Arc<dyn Run>, mount_root: PathBuf) -> Self {
        Self { run, mount_root }
    }

    fn fs_name<'a>(pool: &'a PoolRef) -> Result<&'a str> {
        pool.entry.ceph_fs.as_deref().ok_or_else(|| {
            Error::InvalidAllowlist(format!(
                "storage pool '{}': the `cephfs` driver needs a `cephFs` (the CephFS file \
                 system the subvolumes live in)",
                pool.name
            ))
        })
    }

    fn ctx(pool: &PoolRef) -> CephCtx {
        CephCtx::from_entry(pool.entry)
    }

    fn ceph(&self, ctx: &CephCtx, parts: &[&str]) -> Answer {
        ceph::run(&*self.run, &ctx.argv("ceph", parts))
    }

    /// The owner stamp on a subvolume, if it exists. `Ok(None)` is «no such
    /// subvolume».
    fn stamp_of(&self, ctx: &CephCtx, fs: &str, name: &str) -> Result<Option<MetaStamp>> {
        match self.ceph(
            ctx,
            &["fs", "subvolume", "info", fs, name, "--format", "json"],
        ) {
            Answer::Ok(_) => {}
            Answer::Missing(_) => return Ok(None),
            Answer::Unavailable(m) => return Err(Error::PoolUnavailable(m)),
            Answer::Undetermined(m) => return Err(Error::PoolUndetermined(m)),
        }
        match self.ceph(
            ctx,
            &[
                "fs",
                "subvolume",
                "metadata",
                "ls",
                fs,
                name,
                "--format",
                "json",
            ],
        ) {
            Answer::Ok(out) => Ok(Some(MetaStamp::parse(&out.stdout))),
            // The subvolume is there but carries no metadata yet.
            Answer::Missing(_) => Ok(Some(MetaStamp::default())),
            Answer::Unavailable(m) => Err(Error::PoolUnavailable(m)),
            Answer::Undetermined(m) => Err(Error::PoolUndetermined(m)),
        }
    }

    /// The subvolume's path inside the CephFS (`/volumes/_nogroup/<name>/<uuid>`).
    fn getpath(&self, ctx: &CephCtx, fs: &str, name: &str) -> Result<String> {
        match self.ceph(ctx, &["fs", "subvolume", "getpath", fs, name]) {
            Answer::Ok(out) => {
                let p = out.stdout.trim().to_string();
                if p.is_empty() {
                    Err(Error::PoolUndetermined(format!(
                        "subvolume {name} has no path yet"
                    )))
                } else {
                    Ok(p)
                }
            }
            Answer::Missing(m) => Err(Error::PoolUnavailable(m)),
            Answer::Unavailable(m) => Err(Error::PoolUnavailable(m)),
            Answer::Undetermined(m) => Err(Error::PoolUndetermined(m)),
        }
    }

    /// Mounts the subvolume at its fixed mountpoint, if it is not there already,
    /// and returns the data directory a container writes under.
    fn mount_and_ready(
        &self,
        ctx: &CephCtx,
        pool: &PoolRef,
        fs: &str,
        name: &str,
        subpath: &str,
        uid: u32,
    ) -> Result<PathBuf> {
        let mnt = mountpoint(&self.mount_root, pool.name, name);
        if let Some(parent) = mnt.parent() {
            mounts::ensure_dir(parent)?;
        }
        mounts::ensure_dir(&mnt)?;
        if !is_mounted(&mnt) {
            // `<user>@.<fs>=<subpath>` lets mount.ceph resolve the fsid and the
            // mon addresses from the configuration, and the secret from the
            // keyring beside it — no key ever appears on a command line.
            let dev = format!("{}@.{fs}={subpath}", ctx.user);
            let mut argv = vec![
                "mount".to_string(),
                "-t".into(),
                "ceph".into(),
                dev,
                mnt.display().to_string(),
            ];
            if let Some(conf) = &ctx.conf {
                argv.push("-o".into());
                argv.push(format!("conf={}", conf.display()));
            }
            match ceph::run(&*self.run, &argv) {
                Answer::Ok(_) => {}
                Answer::Missing(m) | Answer::Unavailable(m) => {
                    return Err(Error::PoolUnavailable(m))
                }
                Answer::Undetermined(m) => return Err(Error::PoolUndetermined(m)),
            }
        }
        mounts::prepare_data_dir(&mnt, uid)
    }
}

fn is_mounted(path: &std::path::Path) -> bool {
    mounts::fs_magic(path) == Some(CEPH_SUPER_MAGIC)
}

/// `CEPH_SUPER_MAGIC` from the kernel (`include/uapi/linux/magic.h`).
const CEPH_SUPER_MAGIC: i64 = 0x00c3_6400;

impl StoragePoolDriver for CephFsDriver {
    fn id(&self) -> &'static str {
        ID
    }

    fn probe(&self, pool: &PoolRef) -> PoolProbe {
        let fs = match Self::fs_name(pool) {
            Ok(f) => f,
            Err(e) => {
                return PoolProbe::Unavailable {
                    missing: e.to_string(),
                    remedy: "add `cephFs:` to the pool's entry in the allowlist".into(),
                }
            }
        };
        let ctx = Self::ctx(pool);
        match self.ceph(&ctx, &["fs", "subvolume", "ls", fs, "--format", "json"]) {
            Answer::Ok(_) => PoolProbe::Available,
            Answer::Missing(why) => PoolProbe::Unavailable {
                missing: format!("CephFS '{fs}' does not exist ({why})"),
                remedy: format!(
                    "the cluster administrator creates it: `ceph fs volume create {fs}`"
                ),
            },
            Answer::Unavailable(missing) => PoolProbe::Unavailable {
                missing,
                remedy: "install the Ceph client tools (`ceph-common`) on the node".into(),
            },
            Answer::Undetermined(reason) => PoolProbe::Undetermined {
                reason,
                remedy: format!(
                    "check the cluster is reachable and the keyring is readable ({})",
                    ceph::conf_label(&ctx.conf)
                ),
            },
        }
    }

    fn required(&self, op: PoolOp) -> Privilege {
        match op {
            PoolOp::Probe | PoolOp::Usage => Privilege::Delegated("a readable ceph keyring"),
            // Mounting a CephFS subvolume is root.
            PoolOp::Allocate(_) | PoolOp::Release => Privilege::Helper,
        }
    }

    fn allocate(&self, pool: &PoolRef, req: &VolumeRequest, owner: &Owner) -> Result<Allocation> {
        if req.shape != VolumeShape::Filesystem {
            return Err(Error::PoolUnavailable(format!(
                "storage pool '{}': the `cephfs` driver hands out filesystem volumes only; \
                 a block volume is the `ceph-rbd` driver's",
                pool.name
            )));
        }
        req.volume.check()?;
        let (id, object) = (req.volume.to_string(), req.volume.object());
        let fs = Self::fs_name(pool)?;
        let ctx = Self::ctx(pool);
        let (uid, _) = owner.parts().ok_or_else(|| {
            Error::InvalidPoolRequest(format!("owner '{}' is not <uid>:<root>", owner.id()))
        })?;

        // Already there? Adopt only on this owner's stamp.
        if let Some(stamp) = self.stamp_of(&ctx, fs, &object)? {
            if !stamp.is_for(&req.volume, owner) {
                return Err(Error::PoolConflict(format!(
                    "CephFS subvolume '{object}' exists in '{fs}' and carries no stamp of this \
                     engine for volume '{id}' — it is never adopted by its name; pick another \
                     volume name"
                )));
            }
            let subpath = self.getpath(&ctx, fs, &object)?;
            let path = self.mount_and_ready(&ctx, pool, fs, &object, &subpath, uid)?;
            return Ok(Allocation {
                pool: pool.name.to_string(),
                volume: id,
                shape: VolumeShape::Filesystem,
                path,
                adopted: true,
            });
        }

        // Make it. A size caps the subvolume with a quota; a `cephPool` places
        // its data on a named pool.
        let size = req.size_bytes.to_string();
        let mut parts = vec!["fs", "subvolume", "create", fs, object.as_str()];
        if req.size_bytes > 0 {
            parts.push("--size");
            parts.push(&size);
        }
        if let Some(data_pool) = pool.entry.ceph_pool.as_deref() {
            parts.push("--pool_layout");
            parts.push(data_pool);
        }
        match self.ceph(&ctx, &parts) {
            Answer::Ok(_) => {}
            Answer::Unavailable(m) => return Err(Error::PoolUnavailable(m)),
            Answer::Missing(m) | Answer::Undetermined(m) => return Err(Error::PoolUndetermined(m)),
        }
        let set = |key: &str, value: &str| {
            self.ceph(
                &ctx,
                &[
                    "fs",
                    "subvolume",
                    "metadata",
                    "set",
                    fs,
                    &object,
                    key,
                    value,
                ],
            )
        };
        let _ = set(META_POOL, pool.name);
        // Which volume it is goes before the owner, and has to be there: without
        // it the subvolume would read as a volume of the root.
        let stamped = match req.volume.namespace() {
            Some(_) => set(META_VOLUME, &id),
            None => Answer::Ok(Default::default()),
        };
        let stamped = match stamped {
            Answer::Ok(_) => set(META_OWNER, owner.id()),
            failed => failed,
        };
        match stamped {
            Answer::Ok(_) => {}
            other => {
                let _ = self.ceph(&ctx, &["fs", "subvolume", "rm", fs, &object]);
                return Err(Error::PoolUndetermined(format!(
                    "created subvolume '{object}' but could not stamp it ({other:?}); it was \
                     removed"
                )));
            }
        }
        let subpath = self.getpath(&ctx, fs, &object)?;
        let path = self.mount_and_ready(&ctx, pool, fs, &object, &subpath, uid)?;
        Ok(Allocation {
            pool: pool.name.to_string(),
            volume: id,
            shape: VolumeShape::Filesystem,
            path,
            adopted: false,
        })
    }

    fn release(&self, pool: &PoolRef, volume: &VolumeId, owner: &Owner) -> Result<()> {
        volume.check()?;
        let object = volume.object();
        let fs = Self::fs_name(pool)?;
        let ctx = Self::ctx(pool);
        match self.stamp_of(&ctx, fs, &object)? {
            None => return Ok(()),
            Some(stamp) if !stamp.is_for(volume, owner) => {
                return Err(Error::PoolConflict(format!(
                    "CephFS subvolume '{volume}' carries no stamp of this engine — it is not \
                     released by its name"
                )));
            }
            Some(_) => {}
        }
        // Unmount the fixed mountpoint if it is still mounted.
        let mnt = mountpoint(&self.mount_root, pool.name, &object);
        if is_mounted(&mnt) {
            let _ = ceph::run(
                &*self.run,
                &["umount".to_string(), mnt.display().to_string()],
            );
        }
        match self.ceph(&ctx, &["fs", "subvolume", "rm", fs, &object]) {
            Answer::Ok(_) | Answer::Missing(_) => Ok(()),
            Answer::Unavailable(m) => Err(Error::PoolUnavailable(m)),
            Answer::Undetermined(m) => Err(Error::PoolUndetermined(m)),
        }
    }

    fn usage(&self, pool: &PoolRef) -> PoolUsage {
        // The data pool's room, read the same way RBD reads it.
        let ctx = Self::ctx(pool);
        let Answer::Ok(out) = ceph::run(&*self.run, &ctx.argv("ceph", &["df", "--format", "json"]))
        else {
            return PoolUsage::default();
        };
        let Ok(fs) = Self::fs_name(pool) else {
            return PoolUsage::default();
        };
        let data_pool = pool
            .entry
            .ceph_pool
            .clone()
            .unwrap_or_else(|| format!("cephfs.{fs}.data"));
        crate::rbd::parse_pool_df(&out.stdout, &data_pool)
    }
}

/// The subvolumes a CephFS holds (`ceph fs subvolume ls <fs>`), for the node
/// API's read-only window onto a `cephfs` pool. `Err` is a message to surface.
pub fn list_subvolumes(
    run: &dyn Run,
    ctx: &CephCtx,
    fs: &str,
) -> std::result::Result<Vec<String>, String> {
    match ceph::run(
        run,
        &ctx.argv("ceph", &["fs", "subvolume", "ls", fs, "--format", "json"]),
    ) {
        Answer::Ok(out) => {
            let list: Vec<serde_json::Value> =
                serde_json::from_str(out.stdout.trim()).unwrap_or_default();
            Ok(list
                .into_iter()
                .filter_map(|e| e.get("name").and_then(|n| n.as_str()).map(str::to_string))
                .collect())
        }
        Answer::Missing(m) | Answer::Unavailable(m) | Answer::Undetermined(m) => Err(m),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use delonix_storage::allowlist::Entry;
    use delonix_storage::exec::testing::Script;

    fn pool_entry() -> Entry {
        Entry {
            driver: ID.into(),
            ceph_fs: Some("delonixfs".into()),
            ceph_conf: Some("/etc/ceph/ceph.conf".into()),
            ..Default::default()
        }
    }

    fn owner() -> Owner {
        Owner::of(1000, "/home/walter/.local/share/delonix")
    }

    #[test]
    fn a_pool_without_a_cephfs_is_unavailable() {
        let d = CephFsDriver::new(Arc::new(Script::new()), "/tmp/m".into());
        let entry = Entry {
            driver: ID.into(),
            ..Default::default()
        };
        let pool = PoolRef {
            name: "shared",
            entry: &entry,
        };
        assert!(matches!(d.probe(&pool), PoolProbe::Unavailable { .. }));
    }

    #[test]
    fn probe_available_when_subvolumes_list() {
        let script = Script::new();
        script.on(&["ceph"], 0, "[]", "");
        let d = CephFsDriver::new(Arc::new(script), "/tmp/m".into());
        let entry = pool_entry();
        let pool = PoolRef {
            name: "shared",
            entry: &entry,
        };
        assert_eq!(d.probe(&pool), PoolProbe::Available);
    }

    #[test]
    fn allocate_refuses_a_block_shape() {
        let d = CephFsDriver::new(Arc::new(Script::new()), "/tmp/m".into());
        let entry = pool_entry();
        let pool = PoolRef {
            name: "shared",
            entry: &entry,
        };
        let req = VolumeRequest {
            volume: VolumeId::new(None, "db"),
            shape: VolumeShape::Block,
            size_bytes: 1 << 30,
        };
        assert!(matches!(
            d.allocate(&pool, &req, &owner()),
            Err(Error::PoolUnavailable(_))
        ));
    }

    #[test]
    fn a_subvolume_without_this_stamp_is_never_adopted() {
        let script = Arc::new(Script::new());
        // info → exists
        script.on(
            &[
                "ceph",
                "-c",
                "/etc/ceph/ceph.conf",
                "--id",
                "admin",
                "fs",
                "subvolume",
                "info",
            ],
            0,
            "{}",
            "",
        );
        // metadata ls → another owner
        script.on(
            &[
                "ceph",
                "-c",
                "/etc/ceph/ceph.conf",
                "--id",
                "admin",
                "fs",
                "subvolume",
                "metadata",
                "ls",
            ],
            0,
            r#"{"delonix.io/owner":"999:/other"}"#,
            "",
        );
        let d = CephFsDriver::new(script, "/tmp/m".into());
        let entry = pool_entry();
        let pool = PoolRef {
            name: "shared",
            entry: &entry,
        };
        let req = VolumeRequest {
            volume: VolumeId::new(None, "db"),
            shape: VolumeShape::Filesystem,
            size_bytes: 0,
        };
        assert!(matches!(
            d.allocate(&pool, &req, &owner()),
            Err(Error::PoolConflict(_))
        ));
    }

    #[test]
    fn release_of_a_missing_subvolume_is_ok() {
        let script = Arc::new(Script::new());
        script.on(
            &["ceph"],
            2,
            "",
            "Error ENOENT: subvolume 'db' does not exist",
        );
        let d = CephFsDriver::new(script, "/tmp/m".into());
        let entry = pool_entry();
        let pool = PoolRef {
            name: "shared",
            entry: &entry,
        };
        assert!(d
            .release(&pool, &VolumeId::new(None, "db"), &owner())
            .is_ok());
    }

    #[test]
    fn only_the_stamp_of_the_same_volume_opens_a_namespaced_subvolume() {
        let id = VolumeId::new(Some("team-a"), "db");
        let me = owner();
        let entry = pool_entry();
        let pool = PoolRef {
            name: "p",
            entry: &entry,
        };
        let ask = |volume: &VolumeId| VolumeRequest {
            volume: volume.clone(),
            shape: VolumeShape::Filesystem,
            size_bytes: 1 << 20,
        };
        let stamp = |volume: Option<&str>| {
            let mut m = serde_json::json!({ "delonix.io/owner": me.id() });
            if let Some(v) = volume {
                m["delonix.io/volume"] = v.into();
            }
            m.to_string()
        };
        let refused = |found: Option<&str>, asked: &VolumeId| {
            let script = Arc::new(Script::new());
            script.on(&["ceph"], 0, &stamp(found), "");
            let d = CephFsDriver::new(script.clone(), "/tmp/m".into());
            assert!(
                matches!(
                    d.allocate(&pool, &ask(asked), &me),
                    Err(Error::PoolConflict(_))
                ),
                "{found:?} opened {asked}"
            );
            assert!(
                matches!(d.release(&pool, asked, &me), Err(Error::PoolConflict(_))),
                "{found:?} released {asked}"
            );
            let touched = |c: &Vec<String>| c.iter().any(|a| a == "rm" || a == "create");
            assert!(!script.calls().iter().any(touched));
        };
        // No volume in the stamp is a volume of the root.
        refused(None, &id);
        refused(Some("team-b/db"), &id);
        refused(Some("team-a/db"), &VolumeId::new(None, &id.object()));

        let script = Arc::new(Script::new());
        script.on(&["ceph"], 0, &stamp(Some("team-a/db")), "");
        let d = CephFsDriver::new(script.clone(), "/tmp/m".into());
        d.release(&pool, &id, &me).unwrap();
        let rm = script
            .calls()
            .into_iter()
            .find(|c| c.iter().any(|a| a == "rm"))
            .unwrap();
        assert!(rm.last().unwrap().ends_with(&id.object()), "{rm:?}");
    }

    #[test]
    fn a_new_namespaced_subvolume_that_cannot_be_named_in_its_stamp_is_removed() {
        let entry = pool_entry();
        let pool = PoolRef {
            name: "p",
            entry: &entry,
        };
        let id = VolumeId::new(Some("team-a"), "db");
        struct Fails(Mutex<Vec<Vec<String>>>);
        impl Run for Fails {
            fn run(&self, argv: &[String]) -> std::io::Result<delonix_storage::exec::Output> {
                self.0.lock().unwrap().push(argv.to_vec());
                let has = |w: &str| argv.iter().any(|a| a == w);
                let ok = has("create") || has("rm") || (has("set") && !has(META_VOLUME));
                Ok(delonix_storage::exec::Output {
                    code: Some(if ok { 0 } else { 2 }),
                    stdout: String::new(),
                    stderr: if ok {
                        ""
                    } else {
                        "ENOENT: No such file or directory"
                    }
                    .into(),
                })
            }
        }
        let script = Arc::new(Fails(Mutex::default()));
        let d = CephFsDriver::new(script.clone(), "/tmp/m".into());
        let ask = VolumeRequest {
            volume: id.clone(),
            shape: VolumeShape::Filesystem,
            size_bytes: 1 << 20,
        };
        assert!(d.allocate(&pool, &ask, &owner()).is_err());
        let calls = script.0.lock().unwrap();
        assert!(calls.last().unwrap().iter().any(|a| a == "rm"), "{calls:?}");
        assert!(!calls.iter().any(|c| c.iter().any(|a| a == META_OWNER)));
    }
}
