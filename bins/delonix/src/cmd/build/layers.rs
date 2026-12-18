//! The rootless build's filesystem (ADR-0122, phase 2): a stage is a stack of
//! read-only directories, the image's extracted layers and one directory per
//! step, and every step that changes the tree runs on an overlay of that stack
//! whose empty upper becomes the step's own directory.
//!
//! Nothing here copies a tree. A cache hit adds one directory to the stack. A
//! step that runs leaves its writes in the overlay's upper, which is renamed
//! into the cache. The mounts happen where an unprivileged user may make them:
//! a `RUN`'s overlay is mounted by its work container's init, as any rootless
//! container's is, and a `COPY`, the image's owners and the packaging run in a
//! child that unshares a mount namespace of its own (`__ovlrun`,
//! [`super::super::mapped::ovlrun`]).

use std::path::{Path, PathBuf};

use delonix_linux as runtime;
use delonix_model::{Error, Result};
use delonix_node::generate_id;
use delonix_oci::upper_layer::PackedLayer;
use delonix_oci::{Image, ImageStore};

/// The cache's on-disk format, linked into every stage's hash chain.
///
/// `overlay-v1`: an entry is the upper directory one step left, kept as it is,
/// with overlayfs's own whiteouts (character devices `0:0`) and opaque
/// directories (`user.overlay.opaque`). The `diff-v1` entries of phase 1 (a
/// tar and a list of removed paths) can never match a key of this format, and
/// age out through `system prune`.
pub(crate) const CACHE_FORMAT: &str = "CACHE:overlay-v1";

/// The directory of an entry that holds the step's upper.
const DIFF: &str = "diff";

/// Written into an entry last, before the rename that publishes it (#815): an
/// entry without it was cut short and is never stacked.
const COMMITTED: &str = "committed";

/// The most directories one overlay stacks (`OVL_MAX_STACK` in the kernel).
const MAX_STACK: usize = 500;

/// A stage's tree: read-only directories, highest first, the order
/// `overlay-lowers` takes.
#[derive(Debug, Clone, Default)]
pub(crate) struct Layers(Vec<PathBuf>);

impl Layers {
    /// The image's extracted layers, extracting the ones not extracted yet.
    pub(crate) fn of_image(images: &ImageStore, img: &Image) -> Result<Self> {
        Ok(Self(images.lower_dirs(img)?))
    }

    /// Puts `dir` on top of the stack.
    pub(crate) fn push(&mut self, dir: PathBuf) {
        self.0.insert(0, dir);
    }

    /// The highest directory of the stack, when it has one.
    pub(crate) fn top(&self) -> Option<&Path> {
        self.0.first().map(PathBuf::as_path)
    }

    /// The stack's directories, highest first.
    pub(crate) fn dirs(&self) -> &[PathBuf] {
        &self.0
    }

    /// The `overlay-lowers` lines. A stage of `FROM scratch` has no layer yet,
    /// and an overlay needs at least one, so it stacks an empty directory of
    /// the cache.
    fn lines(&self, cache: &Path) -> Result<Vec<String>> {
        let dirs = if self.0.is_empty() {
            let empty = cache.join("empty");
            std::fs::create_dir_all(&empty)?;
            vec![empty]
        } else {
            self.0.clone()
        };
        if dirs.len() > MAX_STACK {
            return Err(Error::Invalid(super::super::po::tf(
                "this stage stacks {n} layers, and an overlay takes at most {max}",
                &[
                    ("n", &dirs.len().to_string()),
                    ("max", &MAX_STACK.to_string()),
                ],
            )));
        }
        let lines: Vec<String> = dirs
            .iter()
            .map(|d| d.to_string_lossy().into_owned())
            .collect();
        // A `:` would split a lower in two where a mount still takes them as one
        // string, and a newline would split a line of the file. Our own
        // directories are hex digests; the state root is the user's to choose.
        if let Some(bad) = lines.iter().find(|l| l.contains(':') || l.contains('\n')) {
            return Err(Error::Invalid(super::super::po::tf(
                "the build cannot stack a layer whose path contains ':' or a line break: {path}",
                &[("path", bad)],
            )));
        }
        Ok(lines)
    }
}

/// One step's overlay: `<containers>/<id>/` with the stack it runs on, an empty
/// `upper/` for what it writes, and the `merged/` the overlay is mounted on.
pub(crate) struct StepDir {
    /// The id the directory is named by, and the work container's, for a `RUN`.
    pub(crate) id: String,
    pub(crate) dir: PathBuf,
}

impl StepDir {
    pub(crate) fn merged(&self) -> PathBuf {
        self.dir.join("merged")
    }

    pub(crate) fn upper(&self) -> PathBuf {
        self.dir.join("upper")
    }
}

/// Lays out the overlay of a step over `layers`, under the container id `id`,
/// without mounting it: the mount is made by whoever runs the step.
///
/// Mounted `volatile` (ADR-0056): overlayfs then skips the sync of the upper
/// filesystem it would otherwise make when the overlay goes away. Measured on
/// this host, unmounting an overlay after 2.6 GB of writes took 12.9 s, and
/// 0.01 s with `volatile`. The phase-1 cache never synced its layers either.
pub(crate) fn prepare(images: &ImageStore, id: &str, layers: &Layers) -> Result<StepDir> {
    let lines = layers.lines(&super::build_cache_dir())?;
    let dir = images.root().join("containers").join(id);
    for d in ["upper", "work", "merged"] {
        std::fs::create_dir_all(dir.join(d))?;
    }
    std::fs::write(dir.join(ImageStore::LOWERS_FILE), lines.join("\n"))?;
    std::fs::write(dir.join(ImageStore::VOLATILE_FILE), b"")?;
    Ok(StepDir {
        id: id.to_string(),
        dir,
    })
}

/// [`prepare`] under a new id, recorded in `ids` so that the build's cleanup
/// removes the directory with the others.
pub(crate) fn prepare_new(
    images: &ImageStore,
    layers: &Layers,
    ids: &mut Vec<String>,
) -> Result<StepDir> {
    let id = generate_id();
    ids.push(id.clone());
    prepare(images, &id, layers)
}

/// The stacked directory of the cache entry for `hash`, stamped as used, or
/// `None` on a miss. An entry without its completion marker is removed.
pub(crate) fn cached(hash: &str) -> Option<PathBuf> {
    cached_in(&super::build_cache_dir(), hash)
}

fn cached_in(cache: &Path, hash: &str) -> Option<PathBuf> {
    let entry = cache.join(hash);
    let diff = entry.join(DIFF);
    if !diff.is_dir() {
        return None;
    }
    if !entry.join(COMMITTED).exists() {
        remove_tree(&entry);
        return None;
    }
    // Stamp the hit: `system prune` expires an entry by when it was last used,
    // not by when it was made, so the base layers every project rebuilds
    // against stay.
    touch(&entry);
    Some(diff)
}

/// Turns a finished step's upper into a layer and returns the directory to
/// stack: renamed into the cache under `hash`, or left where it is without one
/// (`--no-cache`, or a step that must not be reused), to go with the build's
/// other directories at the end.
///
/// The overlay must be unmounted by now: overlayfs does not allow a change to
/// its upper while it is mounted. A failure to publish costs only the entry,
/// never the build: the step's directory still holds the layer.
pub(crate) fn seal(step: &StepDir, hash: Option<&str>) -> PathBuf {
    seal_in(&super::build_cache_dir(), step, hash)
}

fn seal_in(cache: &Path, step: &StepDir, hash: Option<&str>) -> PathBuf {
    let upper = step.upper();
    let Some(hash) = hash else {
        return upper;
    };
    // Another build of the same state published first: stack its entry, and
    // ours goes with the step's directory.
    if let Some(diff) = cached_in(cache, hash) {
        return diff;
    }
    let tmp = cache.join(format!(".{hash}.{}.tmp", std::process::id()));
    remove_tree(&tmp);
    if std::fs::create_dir_all(&tmp).is_err() {
        return upper;
    }
    if std::fs::rename(&upper, tmp.join(DIFF)).is_err() {
        remove_tree(&tmp);
        return upper;
    }
    let entry = cache.join(hash);
    if std::fs::write(tmp.join(COMMITTED), b"1").is_ok() && std::fs::rename(&tmp, &entry).is_ok() {
        return entry.join(DIFF);
    }
    if std::fs::rename(tmp.join(DIFF), &upper).is_ok() {
        remove_tree(&tmp);
        return upper;
    }
    tmp.join(DIFF)
}

/// Removes the mount points a `RUN --mount` left in the step's upper
/// (`mount_live` creates them inside the container, so they are writes of the
/// step). Same result as the flat tree's cleanup: a target the stack already
/// had shows again as it was, one it did not have is gone. Only an empty file
/// or directory is removed, never through a symbolic link.
pub(crate) fn remove_placeholders(step: &StepDir, targets: &[String]) {
    let upper = step.upper();
    let Ok(canon) = super::canonical_base(&upper) else {
        return;
    };
    for target in targets {
        let path = upper.join(target.trim_start_matches('/'));
        if let Ok(real) = super::confine_to(&canon, &path) {
            if std::fs::symlink_metadata(&real).is_ok_and(|m| m.is_file() && m.len() == 0) {
                let _ = std::fs::remove_file(&real);
            } else {
                let _ = std::fs::remove_dir(&real);
            }
        }
    }
}

/// Puts the image's non-root owners on top of its layers, as a layer of their
/// own (ADR-0062: the extracted layers are all the invoking user's, and the
/// owners an image gives are recorded beside them).
///
/// A layer and not something each step redoes: every step's overlay stacks it,
/// so a `RUN` as the image's user finds its directories its own, and the
/// packaging carries the owners whether or not any `RUN` ran. Changing an owner
/// through the overlay copies the entry up, so the layer holds only the entries
/// the image gives to someone other than root.
///
/// It is the image store's owners layer (ADR-0125), the one every container of
/// the image stacks: `layers` is the image's own stack here, highest first, the
/// same lines a container's `overlay-lowers` starts from, so both find the same
/// directory. When the store cannot give one, the build makes its own, cached
/// by the image's identity, as before. Best-effort, as it was on the flat tree:
/// without it the build behaves as it did before the owners were recorded.
pub(crate) fn add_owners(
    images: &ImageStore,
    img: &Image,
    layers: &mut Layers,
    use_cache: bool,
    ids: &mut Vec<String>,
) {
    let owners = match images.image_owners(img) {
        Ok(o) if !o.is_empty() => o,
        _ => return,
    };
    let lines: Vec<String> = layers
        .0
        .iter()
        .map(|d| d.to_string_lossy().into_owned())
        .collect();
    if let Some(dir) = delonix_oci::owners_layer::obtain(images.root(), &lines, &owners) {
        layers.push(dir);
        return;
    }
    let hash = super::hash_link(&super::hash_link(&img.id, CACHE_FORMAT), "OWNERS");
    if use_cache {
        if let Some(diff) = cached(&hash) {
            layers.push(diff);
            return;
        }
    }
    let Ok(step) = prepare_new(images, layers, ids) else {
        return;
    };
    let index = step.dir.join("base-owners");
    if std::fs::write(&index, delonix_compute::owners::encode(&owners)).is_err() {
        return;
    }
    let (merged, idx) = (step.merged(), index.to_string_lossy().into_owned());
    if run_in(&[&step.dir], &["chown", &merged.to_string_lossy(), &idx]).is_ok() {
        layers.push(seal(&step, use_cache.then_some(hash.as_str())));
    }
}

/// The file a cache entry's OCI layer is kept in, beside its `diff/`.
const OCI_LAYER: &str = "layer.tar.gz";
/// What that layer is ([`PackedLayer`]); written last, so it is the mark that
/// the layer beside it is whole.
const OCI_LAYER_JSON: &str = "layer.json";

/// The OCI layer of a cache entry (ADR-0126 D1): `diff` is the directory
/// [`cached`] returned. Packed the first time it is asked for and kept in the
/// entry, which is never written again once committed, so the layer cannot go
/// stale; `system prune` removes it with the entry.
pub(crate) fn entry_layer(diff: &Path) -> Result<(PathBuf, PackedLayer)> {
    entry_layer_with(diff, pack_upper)
}

/// Whether `dir` is a committed cache entry's `diff/`, the only kind of layer
/// [`entry_layer`] keeps a packed copy beside.
pub(crate) fn is_entry_diff(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| n == DIFF)
        && dir.parent().is_some_and(|e| e.join(COMMITTED).exists())
}

/// Packs `upper` as an OCI layer at `out`, where its owners read right: from
/// inside the build's user namespace when the build is rootless
/// ([`pack_upper_mapped`]), and directly as root.
pub(crate) fn pack_upper(upper: &Path, out: &Path) -> Result<PackedLayer> {
    if runtime::is_rootless() {
        pack_upper_mapped(upper, out)
    } else {
        delonix_oci::upper_layer::pack_upper(upper, out).map_err(Into::into)
    }
}

fn entry_layer_with(
    diff: &Path,
    pack: impl FnOnce(&Path, &Path) -> Result<PackedLayer>,
) -> Result<(PathBuf, PackedLayer)> {
    let entry = diff
        .parent()
        .ok_or_else(|| Error::Invalid(format!("{} is not a cache entry's diff", diff.display())))?;
    let blob = entry.join(OCI_LAYER);
    let json = entry.join(OCI_LAYER_JSON);
    let known = std::fs::read(&json)
        .ok()
        .and_then(|b| serde_json::from_slice::<PackedLayer>(&b).ok());
    if let Some(p) = known {
        // The size is the cheap check that the blob is the one the json names;
        // the digest is checked again by whoever sends it.
        if std::fs::metadata(&blob).is_ok_and(|m| m.len() == p.size) {
            return Ok((blob, p));
        }
    }
    let _ = std::fs::remove_file(&json);
    let packed = pack(diff, &blob)?;
    let tmp = entry.join(format!(".{OCI_LAYER_JSON}.{}", std::process::id()));
    std::fs::write(
        &tmp,
        serde_json::to_vec(&packed).map_err(|e| Error::Invalid(e.to_string()))?,
    )?;
    std::fs::rename(&tmp, &json)?;
    Ok((blob, packed))
}

/// Packs `upper` as an OCI layer at `out`, from inside the build's user
/// namespace (`__ovlrun layer`): there the files a `RUN` gave to a subordinate
/// id read as the ids the image means, and the ones a package left `0600`
/// can be read at all.
fn pack_upper_mapped(upper: &Path, out: &Path) -> Result<PackedLayer> {
    let json = std::env::temp_dir().join(format!("delonix-layer-{}.json", generate_id()));
    let ran = run_in(
        &[],
        &[
            "layer",
            &upper.to_string_lossy(),
            &out.to_string_lossy(),
            &json.to_string_lossy(),
        ],
    );
    let packed = ran.and_then(|()| {
        let b = std::fs::read(&json)?;
        serde_json::from_slice(&b).map_err(|e| Error::Invalid(e.to_string()))
    });
    let _ = std::fs::remove_file(&json);
    packed
}

/// The content key of `rel` in another stage's layers, seen through `view`:
/// the hash runs where the overlay is mounted (`__ovlrun hash`).
pub(crate) fn hash_in(view: &StepDir, rel: &str) -> Result<String> {
    let out = std::env::temp_dir().join(format!("delonix-hash-{}", generate_id()));
    let path = super::safe_join(&view.merged(), rel)?;
    let ran = run_in(
        &[&view.dir],
        &["hash", &path.to_string_lossy(), rel, &out.to_string_lossy()],
    );
    let key = ran.and_then(|()| std::fs::read_to_string(&out).map_err(Into::into));
    let _ = std::fs::remove_file(&out);
    key
}

/// Runs one of the build's tree operations in a child that first mounts the
/// overlay of each step directory in `dirs` at its `merged/`, in a mount
/// namespace of its own (`__ovlrun`). The child is root over the build's user
/// namespace, so it reads and writes every file a `RUN` left, whoever owns it.
///
/// The child's error comes back through a file: its stderr is the terminal the
/// progress lines are drawn on.
pub(crate) fn run_in(dirs: &[&Path], op: &[&str]) -> Result<()> {
    let err = std::env::temp_dir().join(format!("delonix-ovlrun-{}.err", generate_id()));
    let err_s = err.to_string_lossy().into_owned();
    let n = dirs.len().to_string();
    let dirs: Vec<String> = dirs
        .iter()
        .map(|d| d.to_string_lossy().into_owned())
        .collect();
    let mut argv: Vec<&str> = vec!["__ovlrun", &err_s, &n];
    argv.extend(dirs.iter().map(String::as_str));
    argv.extend_from_slice(op);
    let ran = runtime::reexec_userns(&argv);
    let why = std::fs::read_to_string(&err).unwrap_or_default();
    let _ = std::fs::remove_file(&err);
    match ran {
        Some(true) => Ok(()),
        Some(false) if !why.trim().is_empty() => Err(Error::Invalid(why.trim().to_string())),
        Some(false) => Err(Error::Invalid(super::super::po::tf(
            "the build's {op} failed in its mount namespace",
            &[("op", op.first().copied().unwrap_or_default())],
        ))),
        None => Err(Error::Invalid(
            super::super::po::t("a rootless build needs a user namespace to mount its layers")
                .into(),
        )),
    }
}

/// Removes a directory the build made under `<root>/containers`, its overlay's
/// scratch included.
///
/// overlayfs leaves its workdir's `work/` with mode `000`, owned by whoever
/// mounted it: the invoking user, root of the build's user namespace. A plain
/// recursive removal stops there, and so does the single-uid fallback of
/// `remove_tree_mapped`; measured, every step's directory outlived the build.
/// Opening it first needs no privilege, since it is ours.
pub(crate) fn remove_dir(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let scratch = dir.join("work").join("work");
    if std::fs::symlink_metadata(&scratch).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700));
    }
    remove_tree(dir);
}

/// Removes a tree the build made, falling back to the mapped user namespace
/// for the files a `RUN` gave to a subordinate id.
fn remove_tree(path: &Path) {
    if path.exists() && std::fs::remove_dir_all(path).is_err() {
        runtime::remove_tree_mapped(path);
    }
}

/// Sets a path's mtime to now: the cache's "last used" mark.
///
/// `utimensat` with `UTIME_NOW` rather than a marker file, so that the mark is
/// one syscall and nothing else in the entry changes. Best-effort: a cache
/// that fails to record a hit is only a cache that may be evicted sooner than
/// it deserved.
fn touch(path: &Path) {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let now = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_NOW,
    };
    // SAFETY: a valid NUL-terminated path and a two-element `timespec` array,
    // both live for the duration of the call.
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [now, now].as_ptr(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cache entry's layer is packed once: the second ask reads what the
    /// first left, and a blob that does not match its json is packed again.
    #[test]
    fn an_entrys_layer_is_packed_once_and_repacked_when_it_does_not_match() {
        let tmp = tempfile::tempdir().unwrap();
        let diff = tmp.path().join("entry").join(DIFF);
        std::fs::create_dir_all(&diff).unwrap();
        std::fs::write(diff.join("f"), b"x").unwrap();
        let real =
            |u: &Path, o: &Path| delonix_oci::upper_layer::pack_upper(u, o).map_err(Into::into);
        let (blob, first) = entry_layer_with(&diff, real).unwrap();
        assert_eq!(blob, tmp.path().join("entry").join(OCI_LAYER));
        let (_, again) = entry_layer_with(&diff, |_: &Path, _: &Path| -> Result<PackedLayer> {
            panic!("packed a second time")
        })
        .unwrap();
        assert_eq!(first, again);
        // A blob cut short no longer matches its json: packed again.
        std::fs::write(&blob, b"short").unwrap();
        let (_, healed) = entry_layer_with(&diff, real).unwrap();
        assert_eq!(healed, first);
        assert_eq!(std::fs::metadata(&blob).unwrap().len(), first.size);
    }

    /// A failed pack leaves no json, so nothing claims a layer that is not there.
    #[test]
    fn a_failed_pack_leaves_no_record() {
        let tmp = tempfile::tempdir().unwrap();
        let diff = tmp.path().join("entry").join(DIFF);
        std::fs::create_dir_all(&diff).unwrap();
        let e = entry_layer_with(&diff, |_: &Path, _: &Path| -> Result<PackedLayer> {
            Err(Error::Invalid("boom".into()))
        })
        .unwrap_err();
        assert!(e.to_string().contains("boom"));
        assert!(!tmp.path().join("entry").join(OCI_LAYER_JSON).exists());
    }

    /// A stage of `FROM scratch` still mounts: an overlay needs a lower, and the
    /// stack of an empty stage is one empty directory.
    #[test]
    fn an_empty_stage_stacks_one_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let lines = Layers::default().lines(tmp.path()).unwrap();
        assert_eq!(lines.len(), 1);
        let empty = Path::new(&lines[0]);
        assert!(empty.is_dir());
        assert_eq!(std::fs::read_dir(empty).unwrap().count(), 0);
    }

    /// The stack is highest first: what a step adds goes on top.
    #[test]
    fn push_puts_the_newest_layer_on_top() {
        let mut l = Layers(vec![PathBuf::from("/l/image")]);
        l.push(PathBuf::from("/c/step1"));
        l.push(PathBuf::from("/c/step2"));
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            l.lines(tmp.path()).unwrap(),
            ["/c/step2", "/c/step1", "/l/image"]
        );
    }

    /// A path that would split a lower is refused before anything is mounted.
    #[test]
    fn a_layer_path_with_a_colon_is_refused() {
        let l = Layers(vec![PathBuf::from("/state:root/layer")]);
        let tmp = tempfile::tempdir().unwrap();
        assert!(l.lines(tmp.path()).is_err());
    }

    /// A stack deeper than overlayfs takes is refused with the count, instead
    /// of a bare EINVAL from the mount.
    #[test]
    fn a_stack_deeper_than_overlayfs_takes_is_refused() {
        let l = Layers(
            (0..=MAX_STACK)
                .map(|i| PathBuf::from(format!("/l/{i}")))
                .collect(),
        );
        let tmp = tempfile::tempdir().unwrap();
        let e = l.lines(tmp.path()).unwrap_err().to_string();
        assert!(e.contains(&(MAX_STACK + 1).to_string()), "{e}");
    }

    fn step_with_file(root: &Path, name: &str) -> StepDir {
        let step = StepDir {
            id: name.to_string(),
            dir: root.join(name),
        };
        std::fs::create_dir_all(step.upper().join("etc")).unwrap();
        std::fs::write(step.upper().join("etc/f"), name.as_bytes()).unwrap();
        step
    }

    /// Sealing moves the upper into the entry's `diff/`, marked complete, and a
    /// later lookup finds it. Without a hash the upper stays where it is.
    #[test]
    fn seal_moves_the_upper_into_the_cache_and_a_lookup_finds_it() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let step = step_with_file(tmp.path(), "s1");
        let stacked = seal_in(&cache, &step, Some("h1"));
        assert_eq!(stacked, cache.join("h1").join(DIFF));
        assert!(cache.join("h1").join(COMMITTED).exists());
        assert_eq!(std::fs::read(stacked.join("etc/f")).unwrap(), b"s1");
        assert!(!step.upper().exists(), "the upper moved, it was not copied");
        assert_eq!(cached_in(&cache, "h1"), Some(stacked));
        assert!(
            !std::fs::read_dir(&cache)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with('.')),
            "no temporary directory is left behind"
        );

        let other = step_with_file(tmp.path(), "s2");
        assert_eq!(seal_in(&cache, &other, None), other.upper());
        assert!(other.upper().join("etc/f").exists());
    }

    /// Two builds that reach the same state: the second stacks the first's
    /// entry and keeps its own upper where it was, for the cleanup.
    #[test]
    fn a_second_seal_of_the_same_state_stacks_the_first_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let first = seal_in(&cache, &step_with_file(tmp.path(), "a"), Some("h"));
        let second_step = step_with_file(tmp.path(), "b");
        assert_eq!(seal_in(&cache, &second_step, Some("h")), first);
        assert_eq!(std::fs::read(first.join("etc/f")).unwrap(), b"a");
        assert!(second_step.upper().join("etc/f").exists());
    }

    /// An entry whose completion marker is missing was cut short: it is never
    /// stacked, and it is removed.
    #[test]
    fn an_entry_without_its_marker_is_a_miss_and_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let entry = tmp.path().join("h2");
        std::fs::create_dir_all(entry.join(DIFF)).unwrap();
        assert!(cached_in(tmp.path(), "h2").is_none());
        assert!(!entry.exists());
        assert!(cached_in(tmp.path(), "absent").is_none());
    }

    /// A mount point a `RUN --mount` left behind goes; what the step wrote
    /// beside it stays, and a non-empty directory is never removed.
    #[test]
    fn placeholders_go_and_the_steps_writes_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let step = StepDir {
            id: "s".to_string(),
            dir: tmp.path().to_path_buf(),
        };
        let up = step.upper();
        std::fs::create_dir_all(up.join("run/secrets")).unwrap();
        std::fs::write(up.join("run/secrets/token"), b"").unwrap();
        std::fs::create_dir_all(up.join("root/.cache")).unwrap();
        std::fs::create_dir_all(up.join("app")).unwrap();
        std::fs::write(up.join("app/kept"), b"1").unwrap();
        remove_placeholders(
            &step,
            &[
                "/run/secrets/token".into(),
                "/root/.cache".into(),
                "/app".into(),
            ],
        );
        assert!(!up.join("run/secrets/token").exists());
        assert!(!up.join("root/.cache").exists());
        assert!(up.join("app/kept").exists());
    }

    /// A step's directory goes whole after the build, including the `000`
    /// scratch directory overlayfs leaves in its workdir.
    #[test]
    fn a_step_directory_goes_with_its_overlay_scratch() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("c1");
        std::fs::create_dir_all(dir.join("work/work/index")).unwrap();
        std::fs::create_dir_all(dir.join("upper/etc")).unwrap();
        std::fs::set_permissions(
            dir.join("work/work"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        remove_dir(&dir);
        assert!(!dir.exists());
    }

    /// A placeholder path that walks through a symbolic link out of the upper
    /// removes nothing outside it.
    #[test]
    fn a_placeholder_never_follows_a_link_out_of_the_upper() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("victim")).unwrap();
        let step = StepDir {
            id: "s".to_string(),
            dir: tmp.path().join("s"),
        };
        std::fs::create_dir_all(step.upper()).unwrap();
        std::os::unix::fs::symlink(&outside, step.upper().join("run")).unwrap();
        remove_placeholders(&step, &["/run/victim".into()]);
        assert!(outside.join("victim").exists());
    }
}
