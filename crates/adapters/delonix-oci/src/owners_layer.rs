//! An image's owners as a read-only layer of their own, built once and stacked
//! by every rootless container of that image (ADR-0125).
//!
//! The extracted layers are all the invoking user's, and the ownership an
//! image records lives in an index beside them (ADR-0062). A container's init
//! used to give that index back with one `lchown` per entry, and on an overlay
//! every such `lchown` copies the entry up into the container's write layer:
//! measured on `rabbitmq:4.0-management-alpine`, 1554 files and 41 MB per new
//! container, about 2 s on a calm disk and minutes on a saturated one.
//!
//! Here that work is done once, in the engine's mapped user namespace, over an
//! overlay of the image's layers. The overlay's upper — exactly the entries the
//! index names, with their real owners and modes — becomes a directory under
//! `<root>/owners-layers/<key>/diff`, and a container puts it on top of its
//! lower stack.
//!
//! The user namespace is the binary's to enter (a re-exec of itself), so the
//! work goes through a [`Builder`] the binary registers. A process that has not
//! registered one — `delonix-cri`, `delonix-node-api` — gets no layer, and its
//! containers keep the init's pass (ADR-0125 D4).

use crate::owners::{encode, Owner};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The directory, under the store's root, that holds the owners layers.
pub const DIR: &str = "owners-layers";

/// Inside a layer's directory: the upper the build left, the directory stacked.
pub const DIFF: &str = "diff";

/// Inside a layer's directory, written last before the rename that publishes
/// it: a directory without it was cut short and is never stacked.
pub const COMMITTED: &str = "committed";

/// Inside a layer's directory: the lower stack it was built on, one path per
/// line, highest first. The build mounts it (the overlay's own contract), and
/// `system prune` reads it to tell a layer whose image is gone.
pub const LOWERS: &str = "overlay-lowers";

/// Inside a layer's directory: the owners index the build applied.
pub const INDEX: &str = "owners-index";

/// Linked into every key, so a change of what a layer holds never matches an
/// old one.
const FORMAT: &str = "OWNERS-LAYER:v1";

/// What the binary is asked to do with a layer's directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Mount the overlay of [`LOWERS`] at `merged/` with `upper/` and `work/`,
    /// in the mapped user namespace, and give the entries of [`INDEX`] their
    /// owners there.
    Build,
    /// Remove the directory. Its files belong to subordinate ids, which only
    /// the mapped user namespace may unlink.
    Remove,
}

/// The binary's half: runs `op` on the layer directory `dir`. The error is a
/// sentence for a log, never shown as a failure of the container.
pub type Builder = fn(Op, &Path) -> std::result::Result<(), String>;

static BUILDER: OnceLock<Builder> = OnceLock::new();

/// Registers the binary's [`Builder`]. Once per process; a second call is ignored.
pub fn set_builder(f: Builder) {
    let _ = BUILDER.set(f);
}

/// The key of the layer for a lower stack (highest first) and its owners. Both
/// decide what the layer holds: the same index over other layers copies other
/// files.
pub fn key(lowers: &[String], owners: &[Owner]) -> String {
    let mut h = Sha256::new();
    h.update(FORMAT.as_bytes());
    h.update(b"\n");
    for l in lowers {
        h.update(l.as_bytes());
        h.update(b"\n");
    }
    h.update(b"\n");
    h.update(encode(owners));
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `dir` is a finished layer.
pub fn is_committed(dir: &Path) -> bool {
    dir.join(COMMITTED).is_file() && dir.join(DIFF).is_dir()
}

/// The owners layer for a lower stack, built on its first use and the same
/// directory after that.
///
/// `None` when there is nothing to own, when no builder is registered, or when
/// the build failed: the caller then leaves the owners to the init's pass, as
/// before this layer existed.
pub fn obtain(root: &Path, lowers: &[String], owners: &[Owner]) -> Option<PathBuf> {
    if owners.is_empty() || lowers.is_empty() {
        return None;
    }
    let base = root.join(DIR);
    let dir = base.join(key(lowers, owners));
    if is_committed(&dir) {
        return Some(dir.join(DIFF));
    }
    let builder = *BUILDER.get()?;
    let tmp = base.join(format!(
        ".{}.{}.{}.tmp",
        dir.file_name()?.to_string_lossy(),
        std::process::id(),
        seq()
    ));
    let built = lay_out(&tmp, lowers, owners)
        .map_err(|e| e.to_string())
        .and_then(|()| builder(Op::Build, &tmp))
        .and_then(|()| seal(&tmp).map_err(|e| e.to_string()));
    if let Err(e) = built {
        tracing::warn!(error = %e, "owners layer not built; the container's init gives the owners back");
        discard(&tmp, builder);
        return None;
    }
    // Two first containers of the same image can build at once: the first
    // rename publishes, and the second finds the layer there and drops its own.
    if std::fs::rename(&tmp, &dir).is_err() {
        discard(&tmp, builder);
        if !is_committed(&dir) {
            return None;
        }
    }
    Some(dir.join(DIFF))
}

fn seq() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The overlay the build mounts: the stack, an empty upper, the work directory
/// and the mount point, plus the index to apply.
///
/// Mounted `volatile` (ADR-0056, the overlay's own marker). Without it overlayfs
/// syncs every file it copies up before it goes on, and each `lchown` here is a
/// copy-up: measured on `rabbitmq:4.0-management-alpine` (1554 files) with the
/// disk busy, the build took 7.9 minutes. The build cache's layers are mounted
/// the same way (ADR-0122), and an extracted image layer is not synced either;
/// a build cut short is never committed and never stacked.
fn lay_out(tmp: &Path, lowers: &[String], owners: &[Owner]) -> std::io::Result<()> {
    for d in ["upper", "work", "merged"] {
        std::fs::create_dir_all(tmp.join(d))?;
    }
    std::fs::write(tmp.join(crate::ImageStore::VOLATILE_FILE), b"")?;
    std::fs::write(tmp.join(LOWERS), lowers.join("\n"))?;
    std::fs::write(tmp.join(INDEX), encode(owners))
}

/// Turns a built overlay into a layer: the upper becomes [`DIFF`], the scratch
/// goes, and [`COMMITTED`] is written last.
fn seal(tmp: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp.join("upper"), tmp.join(DIFF))?;
    // Both are scratch. `work/work` is left by the kernel with mode 000 and
    // belongs to the invoking user, so it is opened up first; when the removal
    // still fails, a few empty directories are all that stays.
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            tmp.join("work").join("work"),
            std::fs::Permissions::from_mode(0o700),
        );
    }
    let _ = std::fs::remove_dir_all(tmp.join("work"));
    let _ = std::fs::remove_dir(tmp.join("merged"));
    let _ = std::fs::remove_file(tmp.join(crate::ImageStore::VOLATILE_FILE));
    std::fs::write(tmp.join(COMMITTED), b"")
}

fn discard(dir: &Path, builder: Builder) {
    if std::fs::remove_dir_all(dir).is_err() {
        let _ = builder(Op::Remove, dir);
    }
}

/// What `system prune` may remove: every layer built on a lower that `keep`
/// does not keep, and every unfinished build older than an hour.
///
/// A layer is the image's owners over exactly those lowers. Once one of them
/// is gone, no container can be created on it again, and a container that
/// already stands on it pins the same lowers through its own `overlay-lowers`,
/// which `keep` is expected to honour. The hour spares a build running now.
pub fn orphans(root: &Path, keep: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(root.join(DIR)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(3600));
            if old {
                out.push(path);
            }
            continue;
        }
        if !is_committed(&path) {
            continue;
        }
        let Ok(lowers) = std::fs::read_to_string(path.join(LOWERS)) else {
            continue;
        };
        if lowers
            .lines()
            .filter(|l| !l.trim().is_empty())
            .any(|l| !keep(Path::new(l)))
        {
            out.push(path);
        }
    }
    out
}

/// Removes one layer directory, through the registered builder when its files
/// belong to subordinate ids. Says whether it is gone.
pub fn remove(dir: &Path) -> bool {
    if std::fs::remove_dir_all(dir).is_err() {
        if let Some(b) = BUILDER.get() {
            let _ = b(Op::Remove, dir);
        }
    }
    !dir.exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(p: &str, uid: u32) -> Owner {
        Owner {
            path: p.into(),
            uid,
            gid: uid,
        }
    }

    #[test]
    fn the_key_depends_on_the_stack_and_on_the_owners() {
        let lowers = vec!["/s/layers/b".to_string(), "/s/layers/a".to_string()];
        let owners = vec![owner("opt/app", 100)];
        let k = key(&lowers, &owners);
        assert_eq!(k, key(&lowers, &owners), "the same inputs, the same layer");
        assert_ne!(
            k,
            key(&lowers[..1], &owners),
            "another stack copies other files"
        );
        assert_ne!(k, key(&lowers, &[owner("opt/app", 101)]), "another owner");
        let swapped = vec![lowers[1].clone(), lowers[0].clone()];
        assert_ne!(k, key(&swapped, &owners), "the order of the stack matters");
    }

    #[test]
    fn nothing_to_own_or_no_builder_means_no_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let lowers = vec!["/s/layers/a".to_string()];
        assert!(obtain(tmp.path(), &lowers, &[]).is_none());
        assert!(obtain(tmp.path(), &[], &[owner("x", 1)]).is_none());
        // No builder is registered in this test binary.
        assert!(BUILDER.get().is_none());
        assert!(obtain(tmp.path(), &lowers, &[owner("x", 1)]).is_none());
        assert!(
            !tmp.path().join(DIR).exists(),
            "nothing laid out without a builder"
        );
    }

    #[test]
    fn a_committed_layer_is_reused_without_a_builder() {
        let tmp = tempfile::tempdir().unwrap();
        let lowers = vec!["/s/layers/a".to_string()];
        let owners = vec![owner("opt/app", 100)];
        let dir = tmp.path().join(DIR).join(key(&lowers, &owners));
        std::fs::create_dir_all(dir.join(DIFF)).unwrap();
        assert!(
            obtain(tmp.path(), &lowers, &owners).is_none(),
            "uncommitted is never stacked"
        );
        std::fs::write(dir.join(COMMITTED), b"").unwrap();
        assert_eq!(obtain(tmp.path(), &lowers, &owners), Some(dir.join(DIFF)));
    }

    #[test]
    fn a_layer_goes_when_a_lower_it_was_built_on_is_not_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join(DIR);
        let mk = |name: &str, lowers: &str| {
            let d = base.join(name);
            std::fs::create_dir_all(d.join(DIFF)).unwrap();
            std::fs::write(d.join(COMMITTED), b"").unwrap();
            std::fs::write(d.join(LOWERS), lowers).unwrap();
            d
        };
        let live = mk("live", "/s/layers/b\n/s/layers/a");
        let gone = mk("gone", "/s/layers/c\n/s/layers/a");
        // Unfinished, and recent: a build running now.
        std::fs::create_dir_all(base.join(".k.1.0.tmp")).unwrap();
        // Not committed: never touched by the sweep either.
        std::fs::create_dir_all(base.join("half").join(DIFF)).unwrap();

        let keep = |p: &Path| p != Path::new("/s/layers/c");
        let doomed = orphans(tmp.path(), &keep);
        assert_eq!(doomed, vec![gone.clone()]);
        assert!(!doomed.contains(&live));
        assert!(remove(&gone));
        assert!(!gone.exists());
    }
}
