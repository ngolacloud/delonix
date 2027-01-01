//! Mounting the rootfs with **overlay2**: stacks the *layers* (read-only) and
//! adds a write layer per container.

use crate::cas::strip;
use crate::image::{Image, ImageStore};
use crate::owners::{scoped_resolve, Owner};
use crate::{Error, Result};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use std::path::{Path, PathBuf};

/// Layers extracted at the same time on a first run. Each is decompression plus
/// many small writes; past a handful, they only contend for the same disk.
const EXTRACT_WORKERS: usize = 4;

/// Format epoch written into a layer's `.extracted` marker. A cached layer is
/// reused only when its marker records the CURRENT epoch; a missing marker
/// (never finished) or an OLDER token (laid down by an engine whose on-disk
/// layout had a since-fixed defect) is not trusted, so the layer is re-extracted
/// from its immutable CAS blob on next use. This is how upgrading the binary
/// HEALS a poisoned store instead of reusing it verbatim — layer directories are
/// content-addressed by digest, so without an epoch a bad extraction survives
/// forever (the blob and digest never change).
///
/// Epoch history:
/// * `ok` — pre-2026-10-22. OCI `.wh.<name>` whiteouts were unpacked as literal
///   regular files, which the kernel overlay driver does NOT honour as a
///   deletion: the lower-layer file stayed visible and a spurious `.wh.<name>`
///   appeared (broke e.g. `rabbitmq`, `wordpress`/Apache two-MPM). Not trusted.
/// * `2` — whiteouts written as overlay `0/0` character devices (see
///   `owners.rs::write_overlay_whiteout`). The current layout.
const LAYER_EPOCH: &[u8] = b"2";

/// Whether a cached layer directory may be reused: its `.extracted` marker must
/// be a REGULAR file AND record the current [`LAYER_EPOCH`]. See [`LAYER_EPOCH`].
///
/// A marker that is a symlink or a directory was not written by this engine:
/// it came from the layer itself (see [`write_layer_marker`]). Reading through
/// it would follow a link the image chose, so such a layer is never trusted and
/// is extracted again from its blob — where the marker is now written safely.
fn layer_is_current(dir: &Path) -> bool {
    let marker = dir.join(".extracted");
    std::fs::symlink_metadata(&marker).is_ok_and(|m| m.file_type().is_file())
        && std::fs::read(&marker).is_ok_and(|b| b == LAYER_EPOCH)
}

/// Writes the `.extracted` marker into a freshly extracted layer directory.
///
/// The marker lives INSIDE the layer, and the layer's content is the image's:
/// a layer may itself carry an entry named `.extracted`, and `unpack_in` lets a
/// symlink point anywhere (it only confines where the link is placed). A plain
/// `fs::write` follows that link — measured: a one-entry layer
/// `.extracted -> <host file>` truncated the host file and wrote the epoch into
/// it, with the pull reporting success. On a root or CRI node that is a write to
/// any root-owned file from any pulled image.
///
/// So whatever the layer put at that name is removed first (it is about to be
/// replaced by the marker anyway, as it always was), and the marker is created
/// with `O_CREAT|O_EXCL`, which never follows a symlink: if anything reappears
/// at the name, the write fails instead of landing elsewhere. Nothing else
/// writes into this scratch directory — it is exclusive to one extraction.
fn write_layer_marker(dir: &Path) -> Result<()> {
    use std::io::Write;
    let marker = dir.join(".extracted");
    match std::fs::symlink_metadata(&marker) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(&marker)?,
        Ok(_) => std::fs::remove_file(&marker)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)?
        .write_all(LAYER_EPOCH)?;
    Ok(())
}

/// Recursive `chown` of a directory (for user namespace support).
fn chown_recursive(path: &Path, uid: u32, gid: u32) -> Result<()> {
    use std::os::unix::fs::chown;
    let _ = chown(path, Some(uid), Some(gid));
    if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            chown_recursive(&entry?.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// Extracts a *layer* (tar, optionally gzip or zstd) into a directory.
/// Detects the compression by *magic bytes* (gzip `1f 8b`, zstd `28 b5 2f fd`).
#[cfg(test)]
fn extract_layer(data: &[u8], dest: &Path) -> Result<()> {
    extract_layer_from(data, dest).map(|_| ())
}

/// [`extract_layer`] over any reader: the blob is decompressed and unpacked as
/// it is read, so extracting a layer costs a buffer and not the layer's size in
/// memory — which matters once several layers extract at the same time.
///
/// Returns the owners the layer's headers give to someone other than root
/// (ADR-0062): the unpacked files are all owned by whoever runs the engine, so
/// this is the only moment that information exists outside the blob.
fn extract_layer_from(reader: impl std::io::Read, dest: &Path) -> Result<Vec<Owner>> {
    extract_layer_limited(reader, dest, LayerLimits::from_env())
}

/// [`extract_layer_from`] under explicit limits, so a test can reach them
/// without building a layer of the real size.
///
/// The limits are enforced WHILE the layer streams: the byte ceiling by the
/// [`LimitReader`] behind the decompressor, the entry ceiling by the unpack
/// loop. Either one stops the extraction at that point, before the rest is
/// written; the caller removes the partial directory.
fn extract_layer_limited(
    reader: impl std::io::Read,
    dest: &Path,
    limits: LayerLimits,
) -> Result<Vec<Owner>> {
    with_layer_archive(reader, limits.max_bytes, |archive| match archive {
        LayerArchive::Gzip(a) => {
            crate::owners::unpack_recording_limited(a, dest, limits.max_entries)
        }
        LayerArchive::Zstd(a) => {
            crate::owners::unpack_recording_limited(a, dest, limits.max_entries)
        }
        LayerArchive::Plain(a) => {
            crate::owners::unpack_recording_limited(a, dest, limits.max_entries)
        }
    })
    .map_err(|e| layer_error("failed to extract layer", &e))
}

/// The failure of a layer operation: the typed, stable
/// [`Error::LayerLimit`] when a limit was hit (however deep in the `tar` and
/// decompressor stack it surfaced), the generic [`Error::Layer`] otherwise.
fn layer_error(context: &str, e: &std::io::Error) -> Error {
    match crate::owners::exceeded(e) {
        Some(limit) => Error::LayerLimit(format!("{context}: {limit}")),
        None => Error::Layer(format!("{context}: {e}")),
    }
}

/// The non-root owners of a layer blob, from its headers alone. For a layer
/// unpacked by an engine that did not record them — which also unpacked it
/// without its setuid/setgid/sticky bits, restored here in `unpacked`.
fn scan_layer_owners(reader: impl std::io::Read, unpacked: &Path) -> Result<Vec<Owner>> {
    scan_layer_owners_limited(reader, unpacked, LayerLimits::from_env())
}

/// [`scan_layer_owners`] under explicit limits (see [`extract_layer_limited`]).
fn scan_layer_owners_limited(
    reader: impl std::io::Read,
    unpacked: &Path,
    limits: LayerLimits,
) -> Result<Vec<Owner>> {
    with_layer_archive(reader, limits.max_bytes, |archive| match archive {
        LayerArchive::Gzip(a) => crate::owners::scan_limited(a, Some(unpacked), limits.max_entries),
        LayerArchive::Zstd(a) => crate::owners::scan_limited(a, Some(unpacked), limits.max_entries),
        LayerArchive::Plain(a) => {
            crate::owners::scan_limited(a, Some(unpacked), limits.max_entries)
        }
    })
    .map_err(|e| layer_error("failed to read layer headers", &e))
}

type Buffered<R> = std::io::BufReader<R>;

use crate::owners::{LayerLimits, LimitReader};

/// A layer's tar, behind whichever decompressor its magic bytes name. Each is
/// wrapped in a [`LimitReader`] so a bomb cannot drive the decompressor past
/// the uncompressed ceiling (`LayerLimits::max_bytes`).
enum LayerArchive<'a, R: std::io::Read> {
    Gzip(&'a mut tar::Archive<LimitReader<flate2::read::GzDecoder<Buffered<R>>>>),
    Zstd(&'a mut tar::Archive<LimitReader<zstd::stream::read::Decoder<'static, Buffered<R>>>>),
    Plain(&'a mut tar::Archive<LimitReader<Buffered<R>>>),
}

/// Opens a layer blob (gzip `1f 8b`, zstd `28 b5 2f fd`, or a plain tar) and
/// hands the archive to `f`.
fn with_layer_archive<R: std::io::Read, T>(
    reader: R,
    limit: u64,
    f: impl FnOnce(LayerArchive<'_, R>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, reader);
    let head = reader.fill_buf()?;
    let is_gzip = head.starts_with(&[0x1f, 0x8b]);
    let is_zstd = head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]);
    if is_gzip {
        let dec = LimitReader::new(flate2::read::GzDecoder::new(reader), limit);
        f(LayerArchive::Gzip(&mut tar::Archive::new(dec)))
    } else if is_zstd {
        let zd = zstd::stream::read::Decoder::with_buffer(reader)?;
        f(LayerArchive::Zstd(&mut tar::Archive::new(
            LimitReader::new(zd, limit),
        )))
    } else {
        // A plain (uncompressed) tar is no decompression bomb, but the same
        // ceiling costs nothing and keeps the bound uniform; the entry cap in
        // `unpack_recording`/`scan` still covers its many-entries variant.
        f(LayerArchive::Plain(&mut tar::Archive::new(
            LimitReader::new(reader, limit),
        )))
    }
}

/// Applies a *layer* to a FLAT destination (not overlay), handling the OCI
/// *whiteouts*: `.wh.<name>` deletes the target; `.wh..wh..opq` empties the directory. This is
/// what makes the result a portable rootfs (e.g. an OCI *bundle* for `runc`).
fn apply_layer_flat(data: &[u8], dest: &Path) -> Result<()> {
    apply_layer_flat_limited(data, dest, LayerLimits::from_env())
}

/// [`apply_layer_flat`] under explicit limits. The flat path used to be the one
/// extraction with no ceiling at all: it decompressed a layer straight onto the
/// bundle directory however far it expanded.
fn apply_layer_flat_limited(data: &[u8], dest: &Path, limits: LayerLimits) -> Result<()> {
    let reader: Box<dyn std::io::Read> = if data.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::GzDecoder::new(data))
    } else if data.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Box::new(
            zstd::stream::read::Decoder::new(data)
                .map_err(|e| Error::Layer(format!("zstd: {e}")))?,
        )
    } else {
        Box::new(data)
    };
    let mut ar = tar::Archive::new(LimitReader::new(reader, limits.max_bytes));
    ar.set_preserve_permissions(true);
    ar.set_overwrite(true);
    let mut count: u64 = 0;
    for entry in ar.entries().map_err(|e| layer_error("tar", &e))? {
        count += 1;
        if count > limits.max_entries {
            return Err(layer_error(
                "tar entry",
                &crate::owners::too_many_entries(limits.max_entries),
            ));
        }
        let mut entry = entry.map_err(|e| layer_error("tar entry", &e))?;
        let path = entry
            .path()
            .map_err(|e| Error::Layer(format!("tar path: {e}")))?
            .into_owned();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if let Some(target) = name.strip_prefix(".wh.") {
            // SECURITY: a whiteout is our code, not `unpack_in`, so it has to confine
            // its OWN deletes. This used to join the RAW tar path straight into
            // `remove_dir_all`/`remove_file` — a `..`-laden entry (e.g.
            // `../../../../home/<u>/.wh..wh..opq`) deleted files outside `dest`.
            // Reject `..` lexically (`safe_rel`), then resolve the parent SCOPED to
            // `dest` (`scoped_resolve`), so an EARLIER layer entry that planted a
            // symlink at a parent component (`foo -> /etc`) cannot make the delete
            // escape `dest` either. One guard, shared with the overlay whiteout path
            // and `safe_bind_target` — not a third hand-rolled check.
            let Some(safe) = safe_rel(&path) else {
                continue;
            };
            let parent_rel = safe.parent().unwrap_or(Path::new(""));
            let Some(parent) = scoped_resolve(dest, parent_rel) else {
                continue;
            };
            if target == ".wh..opq" {
                if let Ok(rd) = std::fs::read_dir(&parent) {
                    for e in rd.flatten() {
                        let _ = std::fs::remove_dir_all(e.path())
                            .or_else(|_| std::fs::remove_file(e.path()));
                    }
                }
            } else {
                let victim = parent.join(target);
                let _ = std::fs::remove_dir_all(&victim).or_else(|_| std::fs::remove_file(&victim));
            }
            continue;
        }
        // ROOTLESS: many images have read-only directories (e.g. `/usr/lib64` 0555).
        // `unpack_in` creates the dir with that mode and, without CAP_DAC_OVERRIDE (non-root),
        // cannot write the files inside it → silent PermissionDenied
        // → bash/glibc/coreutils disappear from the rootfs. We ensure the parent dir is
        // writable BEFORE extracting, and that each created dir is writable for the owner
        // (as `Archive::unpack` in bulk does, deferring the dirs' permissions).
        let safe = safe_rel(&path);
        if let Some(rel) = &safe {
            if let Some(parent) = rel.parent() {
                if parent.as_os_str().is_empty() {
                } else {
                    let pj = dest.join(parent);
                    let _ = std::fs::create_dir_all(&pj);
                    ensure_owner_writable(&pj);
                }
            }
        }
        let is_dir = entry.header().entry_type().is_dir();
        // Nodes that require privilege are skipped, but a layer that went past a
        // limit while this entry was being written is not one of them.
        if let Err(e) = entry.unpack_in(dest) {
            if crate::owners::exceeded(&e).is_some() {
                return Err(layer_error("tar entry", &e));
            }
        }
        if is_dir {
            if let Some(rel) = &safe {
                ensure_owner_writable(&dest.join(rel));
            }
        }
    }
    Ok(())
}

/// "Safe" relative path (no absolute components nor `..`), so we can
/// pre-create the parent dir without risk of escaping `dest`. `None` if unsafe
/// (we let `unpack_in` reject/handle it).
fn safe_rel(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => return None, // RootDir, ParentDir, Prefix → unsafe
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Ensures the OWNER write bit on a directory (best-effort), so that the
/// following files/subdirs can be written there in rootless mode. Keeps
/// the read/execute and group/other bits.
fn ensure_owner_writable(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(md) = std::fs::metadata(p) {
        if md.is_dir() {
            let mode = md.permissions().mode();
            // A directory needs owner WRITE **and** EXECUTE to
            // create/access entries. `0o555` (r-x, without w) AND `0o644` (rw, without x —
            // e.g. `/etc/containerd` in some images) block the writing of
            // children in rootless → files disappear. We require both (`0o300`).
            if mode & 0o300 != 0o300 {
                let mut perm = md.permissions();
                perm.set_mode(mode | 0o700);
                let _ = std::fs::set_permissions(p, perm);
            }
        }
    }
}

/// Where a layer's owners live: beside its directory, not in it.
fn owners_path(layers_dir: &Path, hex: &str) -> PathBuf {
    layers_dir.join(format!("{hex}.owners"))
}

/// Marks a layer directory as holding the setuid/setgid/sticky bits its blob
/// records. A sibling of the directory, like the owners.
fn modes_marker(layers_dir: &Path, hex: &str) -> PathBuf {
    layers_dir.join(format!("{hex}.modes"))
}

/// A scratch-name discriminator unique within this process. The pid keeps two
/// *processes* from sharing a scratch path; this sequence keeps two *threads* of
/// one process from it too. Without it, two containers of a pod that mount the
/// SAME image at once call `ensure_layers` concurrently, hand the same missing
/// digest to `extract_one`, and both compute `.{hex}.{pid}.tmp` — then one
/// removes and renames the other's half-written scratch, failing its unpack.
/// `cas::tmp_path` and `ImageStore::save` already carry this same `{pid}-{seq}`
/// fix; the overlay scratch paths had been missed.
fn scratch_seq() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Writes an owners index through a temporary file, so a reader never sees half
/// of one.
fn write_owners(path: &Path, owners: &[Owner]) -> Result<()> {
    let tmp = path.with_extension(format!(
        "owners.{}-{}.tmp",
        std::process::id(),
        scratch_seq()
    ));
    std::fs::write(&tmp, crate::owners::encode(owners))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Whether a migrated container's write layer still holds `path` exactly as the
/// flat unpack left it, so recording the image's owner for it takes nothing
/// away. `path` is the entry under `upper/`.
///
/// Three answers, and only the first one adds an entry the container could
/// object to:
///
/// - present and owned `0:0` — what `apply_layer_flat` writes, since it applies
///   no ownership at all. Nobody has claimed it; the image's owner is the only
///   one it ever had a right to.
/// - absent — the lower serves it, and a lower layer is root-owned too (rootless
///   cannot chown a layer to a foreign uid, which is the whole reason the index
///   exists). Nothing of the container's is at stake.
/// - present and owned by anyone else — the container wrote it as a mapped
///   subuid, or the operator chowned it. Either way somebody chose that owner
///   and the index must not name the path.
///
/// Any other `stat` failure (a directory the container `chmod 700`d as a subuid,
/// which the invoking uid cannot traverse) is read as "claimed", not as absent:
/// the entry is dropped. Dropping one costs the container an owner it already
/// did not have; keeping one wrongly costs it an owner it does.
fn untouched_by_the_container(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) => m.uid() == 0 && m.gid() == 0,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Whether any process's mount table names `dir` — a live overlay with it as
/// a lowerdir, in whatever mount namespace the container is.
fn layer_mounted_anywhere(dir: &Path) -> bool {
    let Some(needle) = dir.to_str() else {
        return true;
    };
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return true; // cannot tell: keep it
    };
    rd.flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|e| std::fs::read_to_string(e.path().join("mountinfo")).ok())
        .any(|m| mountinfo_names(&m, needle))
}

/// Whether a mount table names `path` as a whole path component sequence (so
/// `layers/ab` does not match `layers/abc`). PURE.
fn mountinfo_names(mountinfo: &str, path: &str) -> bool {
    mountinfo.match_indices(path).any(|(i, _)| {
        let after = mountinfo[i + path.len()..].chars().next();
        !matches!(after, Some(c) if c.is_ascii_hexdigit() || c == '.' || c == '-' || c == '_')
    })
}

/// Atomically publishes a freshly-extracted `tmp` layer directory as `dir`,
/// REPLACING whatever might already be sitting there.
///
/// `rename(2)` refuses to land a directory on top of a non-empty one
/// (`ENOTEMPTY`) — so once `dir` exists without ever having been marked
/// `.extracted` (a partial extraction from a crashed/killed run, or content
/// left behind by an older, buggy extractor), it stayed there FOREVER: every
/// later `ensure_layers` call re-extracted correctly into a fresh `tmp` and
/// then silently discarded that correct work, because the plain
/// `rename(&tmp, &dir)` onto the stale, non-empty `dir` always failed.
/// Measured live: a `kindest/node:v1.34.0` layer stuck at 3 entries total
/// (no `/usr`, no `/bin` — every exec inside the image failed with `ENOENT`)
/// for weeks, re-"extracted" without error on every `container run`, never
/// actually landing the fix.
///
/// The swap: move whatever is at `dir` out of the way first (rename onto a
/// VACANT path always succeeds), THEN rename `tmp` into `dir`'s now-vacant
/// place, THEN remove the displaced old directory. A reader that already
/// opened `dir` (an overlay mount already using the stale lowerdir) keeps
/// its inode — Unix rename only repoints the directory ENTRY — so an
/// in-flight container is undisturbed; only callers arriving after the swap
/// see the fix. If the second rename fails, the first is undone so `dir`
/// is never left missing for whoever else is reading it.
///
/// Several publishers of the same digest race here when the containers of a pod
/// mount one freshly pulled image together, and every one of them holds a
/// correct copy. So a CURRENT `dir` is never displaced: it is adopted. A lost
/// race — our `rename(tmp, dir)` refused with `ENOTEMPTY`/`EEXIST` because a
/// peer published first — is not an answer either, because by the time we look
/// a third publisher may already have displaced that peer's copy and left `dir`
/// vacant. We look again, from the top, up to [`PUBLISH_ATTEMPTS`] times.
fn publish_layer_dir(tmp: &Path, dir: &Path) -> Result<()> {
    let Some(parent) = dir.parent() else {
        std::fs::rename(tmp, dir)?;
        return Ok(());
    };
    let name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("layer");
    let mut attempt = 0;
    loop {
        if layer_is_current(dir) {
            let _ = std::fs::remove_dir_all(tmp);
            return Ok(());
        }
        let doomed = parent.join(format!(
            ".{name}.doomed.{}-{}",
            std::process::id(),
            scratch_seq()
        ));
        let displaced = std::fs::rename(dir, &doomed).is_ok();
        match std::fs::rename(tmp, dir) {
            Ok(()) => {
                if displaced {
                    reap_displaced(&doomed, dir);
                }
                return Ok(());
            }
            Err(e) => {
                // A peer took `dir` between our displacement and our rename.
                // Put back what we moved if the place is still vacant; if it is
                // not, what we moved is superseded.
                if displaced && std::fs::rename(&doomed, dir).is_err() {
                    reap_displaced(&doomed, dir);
                }
                attempt += 1;
                let lost_a_race = matches!(
                    e.raw_os_error(),
                    Some(nix::libc::ENOTEMPTY | nix::libc::EEXIST)
                );
                if !lost_a_race || attempt >= PUBLISH_ATTEMPTS {
                    if layer_is_current(dir) {
                        let _ = std::fs::remove_dir_all(tmp);
                        return Ok(());
                    }
                    return Err(e.into());
                }
            }
        }
    }
}

/// How many times [`publish_layer_dir`] looks again after losing a race. Each
/// lost race means another publisher moved `dir` in the meantime, so the loop
/// ends as soon as the publishers do; the bound only keeps a filesystem that
/// answers `ENOTEMPTY` for some other reason from spinning forever.
const PUBLISH_ATTEMPTS: u32 = 16;

/// Removes a layer directory [`publish_layer_dir`] displaced — unless a mount
/// still names the layer.
///
/// The displaced copy may be the LOWERDIR of a running container — every layer
/// extracted before the current epoch is re-extracted once, and the container
/// that already mounted it is still on it; so may a peer's current copy that
/// lost a publishing race. Deleting the files under a live overlay is undefined
/// behaviour. It stays as `.<hex>.doomed.*` while any mount names the layer,
/// and the image GC reaps it once none does.
fn reap_displaced(doomed: &Path, dir: &Path) {
    if !layer_mounted_anywhere(dir) {
        let _ = std::fs::remove_dir_all(doomed);
    }
}

impl ImageStore {
    /// Extracts an image into a FLAT rootfs at `dest` (applies all layers in
    /// order, with *whiteouts*) — the basis of an OCI runtime *bundle* (C1).
    pub fn export_rootfs(&self, image: &Image, dest: &Path) -> Result<()> {
        std::fs::create_dir_all(dest)?;
        for digest in &image.layers {
            let data = self.cas().read(digest)?;
            apply_layer_flat(&data, dest)?;
        }
        Ok(())
    }

    /// Ensures each *layer* is extracted into `layers/<hex>/` (cached). The
    /// extraction is **atomic**: it goes to its own temporary directory and only
    /// then is renamed to the final destination. This way, several `run`s of the SAME
    /// image in parallel do not trample each other writing the same files
    /// (robustness under concurrency — see `tools/stress.sh`).
    ///
    /// The missing layers extract **in parallel**, up to [`EXTRACT_WORKERS`] at a
    /// time: each goes to its own directory, so nothing orders them — the order
    /// that matters is the overlay's `lowerdir`, and that comes from the returned
    /// list, which keeps the image's order. A digest the image lists twice (empty
    /// layers repeat) is extracted once: two workers on one digest would share
    /// its scratch directory.
    fn ensure_layers(&self, image: &Image) -> Result<Vec<PathBuf>> {
        let layers_dir = self.root().join("layers");
        let dirs: Vec<PathBuf> = image
            .layers
            .iter()
            .map(|d| layers_dir.join(strip(d)))
            .collect();
        let mut missing: Vec<&str> = Vec::new();
        for (digest, dir) in image.layers.iter().zip(&dirs) {
            if !layer_is_current(dir) && !missing.iter().any(|m| strip(m) == strip(digest)) {
                missing.push(digest);
            }
        }
        if missing.is_empty() {
            return Ok(dirs);
        }
        std::fs::create_dir_all(&layers_dir)?;
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, EXTRACT_WORKERS)
            .min(missing.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failure: std::sync::Mutex<Option<Error>> = std::sync::Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(digest) = missing.get(i) else { break };
                    if failure.lock().map_or(true, |f| f.is_some()) {
                        break;
                    }
                    if let Err(e) = self.extract_one(digest, &layers_dir) {
                        if let Ok(mut f) = failure.lock() {
                            f.get_or_insert(e);
                        }
                        break;
                    }
                });
            }
        });
        match failure.into_inner() {
            Ok(Some(e)) => Err(e),
            Ok(None) => Ok(dirs),
            Err(_) => Err(Error::Layer("a layer extraction thread panicked".into())),
        }
    }

    /// Extracts one layer into `layers/<hex>/`, atomically — see [`Self::ensure_layers`].
    fn extract_one(&self, digest: &str, layers_dir: &Path) -> Result<()> {
        let hex = strip(digest);
        let dir = layers_dir.join(hex);
        if layer_is_current(&dir) {
            return Ok(());
        }
        // Scratch exclusive to THIS extraction attempt. Within one
        // `ensure_layers` each digest goes to a single worker, but two separate
        // `ensure_layers` calls race the same digest when two containers of a pod
        // mount the same image at once — so pid alone is not enough to keep their
        // scratch apart; `scratch_seq` discriminates the concurrent attempts.
        let tmp = layers_dir.join(format!(
            ".{hex}.{}-{}.tmp",
            std::process::id(),
            scratch_seq()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        // The owners go to a SIBLING of the layer directory, never inside it:
        // whatever is inside becomes a file of every container of the image.
        // Written before the directory is published, so a published layer never
        // lacks them; a layer published by an older engine has none, and
        // `layer_owners` reads its headers instead.
        let extracted = std::fs::File::open(self.cas().path(digest))
            .map_err(Error::from)
            .and_then(|f| extract_layer_from(f, &tmp))
            .and_then(|owners| write_owners(&owners_path(layers_dir, hex), &owners))
            .and_then(|()| std::fs::write(modes_marker(layers_dir, hex), b"").map_err(Error::from))
            .and_then(|()| write_layer_marker(&tmp));
        if let Err(e) = extracted {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
        // Publish atomically. If another extraction already finished (the
        // marker appeared while we were extracting our own copy), theirs
        // wins and `publish_layer_dir` discards ours — same outcome either
        // way, since both are correct extractions of the same immutable
        // digest. Otherwise it REPLACES whatever is at `dir` (missing, a
        // stale/broken leftover with no marker, or a layer from an older
        // [`LAYER_EPOCH`]) with our fresh copy — seeing `dir` merely EXIST
        // here is not proof it is valid; only a CURRENT marker is.
        if let Err(e) = publish_layer_dir(&tmp, &dir) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// The base directory of a container in the image store.
    fn container_dir(&self, container_id: &str) -> PathBuf {
        self.root().join("containers").join(container_id)
    }

    /// Mounts the overlay rootfs of a container and returns the `merged` path.
    pub fn mount_rootfs(&self, image: &Image, container_id: &str) -> Result<PathBuf> {
        self.mount_rootfs_with(image, container_id, false)
    }

    /// [`Self::mount_rootfs`], optionally `volatile` (ADR-0056). A `volatile`
    /// overlay leaves `work/work/incompat/volatile` behind and the kernel refuses
    /// to mount that workdir again, even after a clean unmount — so the workdir
    /// is emptied first. It is scratch and holds no state.
    fn mount_rootfs_with(
        &self,
        image: &Image,
        container_id: &str,
        volatile: bool,
    ) -> Result<PathBuf> {
        let lowers = self.ensure_layers(image)?;
        if lowers.is_empty() {
            return Err(Error::NoLayers);
        }
        // Root mode unpacks layers without their owners too (ADR-0062).
        let owners = self.image_owners(image)?;
        let merged =
            self.mount_overlay_from_lowers(&lowers, Some(&owners), container_id, volatile)?;
        // The stack this container's upper was written against, for the next
        // `start` (see [`Self::remount_recorded_rootfs`]). Best effort: without
        // it a start falls back to resolving the image, as it always did.
        let listed: String = lowers
            .iter()
            .map(|p| format!("{}\n", p.display()))
            .collect();
        let _ = std::fs::write(
            self.container_dir(container_id)
                .join(Self::ROOT_LOWERS_FILE),
            listed,
        );
        Ok(merged)
    }

    /// Root mode: the lower stack a container was FIRST mounted with, one path
    /// per line, in the order [`Self::mount_rootfs`] got it.
    pub const ROOT_LOWERS_FILE: &'static str = "root-lowers";

    /// Root mode `start`: mounts the container again on the SAME layers it was
    /// created on. `None` when there is no record of them (a container from
    /// before it was kept) or one of those layers is gone — the caller then
    /// resolves the image as before.
    ///
    /// A `start` used to resolve the TAG again (and pull it when missing): after
    /// a re-tag or a re-pull, a stopped container came back with its upper —
    /// its own writes, its whiteouts — laid over a DIFFERENT image's layers,
    /// with nothing saying so (2026-12-02 production review). The rootless path
    /// never had that defect: its `overlay-lowers` file pins the stack.
    pub fn remount_recorded_rootfs(&self, container_id: &str) -> Option<Result<PathBuf>> {
        let raw = std::fs::read_to_string(
            self.container_dir(container_id)
                .join(Self::ROOT_LOWERS_FILE),
        )
        .ok()?;
        let lowers: Vec<PathBuf> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        if lowers.is_empty() || !lowers.iter().all(|p| p.is_dir()) {
            return None;
        }
        // The owners file the first mount wrote is kept as it is.
        Some(self.mount_overlay_from_lowers(&lowers, None, container_id, false))
    }

    /// Mounts an EMPTY-base overlay for a `FROM scratch` BUILD work container: a
    /// single empty lower and a writable upper. The normal [`Self::mount_rootfs`]
    /// path refuses a zero-layer image (DX-1410, `NoLayers`) because `run` has no
    /// use for one — but a scratch build needs a writable tree for `COPY`/`RUN` to
    /// fill, and `commit_upper` then packs its upper as the image's one layer.
    /// Without this the rootful commit path produced a layerless image that
    /// `image save`/`push` refused (ADR-0083 debt). The empty lower lives in the
    /// container's own base dir, so `unmount_rootfs` removes it with the rest of
    /// the ephemeral work container.
    pub fn mount_scratch_rootfs(&self, container_id: &str) -> Result<PathBuf> {
        let empty = self.container_dir(container_id).join("scratch-lower");
        std::fs::create_dir_all(&empty)?;
        self.mount_overlay_from_lowers(&[empty], Some(&[]), container_id, false)
    }

    /// Lays down `upper`/`work`/`merged` and mounts an overlay with `lowers`
    /// (highest first), recording `owners` for the init to apply (ADR-0062).
    /// Shared by [`Self::mount_rootfs`] (image layers) and
    /// [`Self::mount_scratch_rootfs`] (one empty lower).
    fn mount_overlay_from_lowers(
        &self,
        lowers: &[PathBuf],
        owners: Option<&[Owner]>,
        container_id: &str,
        volatile: bool,
    ) -> Result<PathBuf> {
        let base = self.container_dir(container_id);
        let upper = base.join("upper");
        let work = base.join("work");
        let merged = base.join("merged");
        if volatile {
            let _ = std::fs::remove_dir_all(&work);
        }
        for d in [&upper, &work, &merged] {
            std::fs::create_dir_all(d)?;
        }
        if let Some(owners) = owners {
            write_owners(&base.join(Self::OWNERS_FILE), owners)?;
        }

        let top = delonix_host::whiteout::hide_store_marker(&base.join("wh"));
        let below = lowers.iter().rev();
        let lowerdir = top
            .into_iter()
            .chain(below.map(|p| p.to_string_lossy().into_owned()))
            .collect::<Vec<_>>()
            .join(":");
        let opts = format!(
            "lowerdir={lowerdir},upperdir={},workdir={}",
            upper.display(),
            work.display()
        );
        let mount_with = |opts: &str| {
            mount(
                Some("overlay"),
                &merged,
                Some("overlay"),
                MsFlags::empty(),
                Some(opts),
            )
        };
        let mounted = if volatile {
            // A kernel without `volatile` (before 5.10) refuses it with EINVAL: the
            // container still starts, without the optimisation (ADR-0056 D3).
            match mount_with(&format!("{opts},volatile")) {
                Err(nix::errno::Errno::EINVAL) => mount_with(&opts),
                other => other,
            }
        } else {
            mount_with(&opts)
        };
        mounted.map_err(|e| Error::OverlayMount(e.to_string()))?;

        Ok(merged)
    }

    /// Name of the file that marks a container directory as OVERLAY-backed and
    /// carries its lower stack (one absolute path per line, highest layer
    /// first — already in `lowerdir=` order).
    ///
    /// It is an on-disk contract on purpose, not a field threaded through
    /// `RunSpec`: the rootless paths re-exec the binary (`--net <custom>` goes
    /// through `nsenter … ip netns exec`, `--pod` likewise), and anything the
    /// mount needs has to survive that boundary. A sibling file next to
    /// `merged/` does; a struct built before the re-exec does not.
    pub const LOWERS_FILE: &'static str = "overlay-lowers";

    /// Next to [`Self::LOWERS_FILE`]: the entries the image gives to a user or
    /// group other than root, as `owners::encode` writes them. The container's
    /// init applies them once, instead of handing the whole root filesystem to
    /// the container's user (ADR-0062).
    pub const OWNERS_FILE: &'static str = delonix_compute::owners::OWNERS_FILE;

    /// Next to [`Self::OWNERS_FILE`]: the lower stack carries the owners as a
    /// layer (ADR-0125), so the init gives none back on the root filesystem.
    pub const LAYERED_FILE: &'static str = delonix_compute::owners::LAYERED_FILE;

    /// The owners of `image` as a container sees it — per path, the topmost
    /// layer holding it decides. Layers unpacked before the engine recorded
    /// owners are read from their blob's headers, once, and remembered.
    pub fn image_owners(&self, image: &Image) -> Result<Vec<Owner>> {
        let dirs = self.ensure_layers(image)?;
        let layers_dir = self.root().join("layers");
        let mut layers = Vec::with_capacity(dirs.len());
        for (dir, digest) in dirs.into_iter().zip(&image.layers) {
            layers.push((dir, self.layer_owners(digest, &layers_dir)?));
        }
        Ok(crate::owners::merge(&layers))
    }

    /// Records [`Self::OWNERS_FILE`] for a container that ALREADY exists, and
    /// says whether it did.
    ///
    /// For the flat→overlay migration (`migrate_flat_to_overlay`), which is the
    /// one moment a legacy container can acquire the index at all: its flat tree
    /// was unpacked by `apply_layer_flat`, which applies no ownership, so the
    /// image's non-root owners are neither in the tree nor on record — and the
    /// container is stopped, so there is no init to race.
    ///
    /// `false` when `container_id` is not overlay-backed. The index is a sibling
    /// of `merged/` and the init reads it beside whatever rootfs it was given,
    /// so one left next to a FLAT `rootfs/` would be applied to the container's
    /// own tree by the next start, whether or not the migration that wrote it
    /// ever committed. Gating on [`Self::LOWERS_FILE`] — the migration's commit
    /// point — makes that impossible here instead of trusting every caller to
    /// check first.
    ///
    /// Only the entries the flat unpack LEFT UNTOUCHED are recorded, and that
    /// is what separates this from `prepare_overlay`'s index. A container made
    /// by the current binary gets its index before it has run once, so applying
    /// it cannot overwrite anything of its own. This one is handed to a
    /// container that has already lived: `apply_image_owners` chowns every path
    /// the index names, and since PR #886 it does so whatever uid the first
    /// process has, so an `overlay-owners` naming a path the operator chowned
    /// INSIDE the container would revert it on the next start — once, because
    /// the init then marks the index applied. `untouched_by_the_container`
    /// keeps those paths out.
    pub fn record_container_owners(&self, image: &Image, container_id: &str) -> Result<bool> {
        let base = self.container_dir(container_id);
        if !base.join(Self::LOWERS_FILE).exists() {
            return Ok(false);
        }
        let upper = base.join("upper");
        let owners: Vec<Owner> = self
            .image_owners(image)?
            .into_iter()
            .filter(|o| untouched_by_the_container(&upper.join(&o.path)))
            .collect();
        write_owners(&base.join(Self::OWNERS_FILE), &owners)?;
        Ok(true)
    }

    /// One layer's owners: its sidecar, or — for a layer an older engine
    /// unpacked — the headers of its blob, written down for the next reader.
    fn layer_owners(&self, digest: &str, layers_dir: &Path) -> Result<Vec<Owner>> {
        let hex = strip(digest);
        let path = owners_path(layers_dir, hex);
        // The modes marker says this layer directory has its special bits: it was
        // unpacked by an engine that keeps them, or already healed. Without it
        // the headers are read once more, even when the owners are on record.
        let modes = modes_marker(layers_dir, hex);
        match std::fs::read(&path) {
            Ok(bytes) if modes.exists() => Ok(crate::owners::decode(&bytes)),
            Ok(_) => self.scan_and_record(digest, layers_dir, &path, &modes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.scan_and_record(digest, layers_dir, &path, &modes)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn scan_and_record(
        &self,
        digest: &str,
        layers_dir: &Path,
        owners_file: &Path,
        modes: &Path,
    ) -> Result<Vec<Owner>> {
        let unpacked = layers_dir.join(strip(digest));
        let owners = std::fs::File::open(self.cas().path(digest))
            .map_err(Error::from)
            .and_then(|f| scan_layer_owners(f, &unpacked))?;
        write_owners(owners_file, &owners)?;
        std::fs::write(modes, b"")?;
        Ok(owners)
    }

    /// Marker next to [`Self::LOWERS_FILE`]: this container's overlay is mounted
    /// `volatile` (ADR-0056). Written only for a container whose write layer is
    /// discarded when it exits (`--rm`), because `volatile` skips every sync of the
    /// upper filesystem — and with it the wait, at exit, for everything dirty on
    /// the host filesystem.
    pub const VOLATILE_FILE: &'static str = "overlay-volatile";

    /// The extracted layer directories of an image, highest first — the exact
    /// `lowerdir=` order. Extracts and caches them if needed.
    ///
    /// Public for the flat→overlay migration, which needs the lower stack
    /// WITHOUT creating a write layer: `prepare_overlay` would also write the
    /// marker, and that file is the migration's commit point — writing it early
    /// would declare a container migrated before it is.
    pub fn lower_dirs(&self, image: &Image) -> Result<Vec<PathBuf>> {
        let lowers = self.ensure_layers(image)?;
        Ok(lowers.into_iter().rev().collect())
    }

    /// Prepares an overlay rootfs for a container WITHOUT mounting it, and
    /// returns the `merged` path the mount will land on.
    ///
    /// This is the rootless counterpart of [`Self::mount_rootfs`]: there, the
    /// engine is real root and mounts on the host right away; here it cannot —
    /// an unprivileged `mount(2)` on the host is EPERM, and the overlay can only
    /// be mounted from INSIDE the container's user namespace (where the creator
    /// holds full caps). So this call does the part that must happen outside
    /// (extract/cache the layers, create the write layer) and leaves the mount
    /// to `delonix-linux`'s `setup_rootfs`, which reads [`Self::LOWERS_FILE`].
    ///
    /// What this replaces is a FULL COPY of the image per container
    /// (`export_rootfs`): measured on this host, 21 containers of the same
    /// `kaeso-odoo:16` held 21 physical copies of the same 2.1 GiB tree, every
    /// file at `nlink == 1` — ~39 GiB of byte-identical duplication, and 13 s of
    /// I/O on every `run`. The layers under `layers/<hex>/` were already shared
    /// and already had the right ownership for the container's uid map; nothing
    /// pointed at them.
    ///
    /// `volatile` writes [`Self::VOLATILE_FILE`], and its absence REMOVES one: a
    /// marker left by an earlier preparation must never outlive the decision.
    pub fn prepare_overlay(
        &self,
        image: &Image,
        container_id: &str,
        volatile: bool,
    ) -> Result<PathBuf> {
        let lowers = self.ensure_layers(image)?;
        if lowers.is_empty() {
            return Err(Error::NoLayers);
        }
        // A `:` would split the mount option into two lowerdirs and silently
        // point the overlay at a path that does not exist. Our own layer
        // directories are hex digests and cannot contain one, but the state root
        // is user-supplied (`DELONIX_ROOT`), so refuse instead of assuming.
        if let Some(bad) = lowers.iter().find(|p| p.to_string_lossy().contains(':')) {
            return Err(Error::UnusableStateRoot(format!(
                "state root path contains ':' and cannot back an overlay: {}",
                bad.display()
            )));
        }
        let base = self.container_dir(container_id);
        for d in ["upper", "work", "merged"] {
            std::fs::create_dir_all(base.join(d))?;
        }
        // Highest layer first, which is what `lowerdir=` expects — the same
        // `.rev()` that `mount_rootfs` applies, done ONCE here so the reader
        // never has to know the store's layer order.
        let mut lines: Vec<String> = lowers
            .iter()
            .rev()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        // What the image gives to users other than root (ADR-0062). Built
        // once into a layer every container of the image stacks (ADR-0125);
        // without one, the init gives them back on this container's own write
        // layer, as it always did.
        let owners = self.image_owners(image)?;
        let layered = crate::owners_layer::obtain(self.root(), &lines, &owners);
        if let Some(layer) = &layered {
            lines.insert(0, layer.to_string_lossy().into_owned());
        }
        std::fs::write(base.join(Self::LOWERS_FILE), lines.join("\n"))?;
        // Same on-disk contract as the lowers, for the same reason: it has to
        // survive the re-exec. Written even with the layer: the init reads it
        // to give an empty named volume to the image's owner of its mount point.
        write_owners(&base.join(Self::OWNERS_FILE), &owners)?;
        let layered_marker = base.join(Self::LAYERED_FILE);
        if layered.is_some() {
            std::fs::write(&layered_marker, b"")?;
        } else if let Err(e) = std::fs::remove_file(&layered_marker) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
        let marker = base.join(Self::VOLATILE_FILE);
        if volatile {
            std::fs::write(&marker, b"")?;
        } else if let Err(e) = std::fs::remove_file(&marker) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
        Ok(base.join("merged"))
    }

    /// Prepares a new container's rootfs from an image: an overlay over the SHARED
    /// layer cache in both modes — mounted here in root mode, mounted by the
    /// container's own init in rootless (see `ImageStore::prepare_overlay`). Same
    /// rule used by `container run`.
    ///
    /// Rootless used to take a FULL COPY of the image instead (`export_rootfs`), and
    /// the cost was not marginal: measured on this host, 21 containers of the same
    /// `kaeso-odoo:16` image held 21 separate physical copies of the same 2.1 GiB
    /// tree — every file at `nlink == 1`, ~39 GiB of byte-identical duplication —
    /// and every `run` paid 13 s of I/O to make one more. The layer cache under
    /// `layers/<hex>/` was already shared and already had the ownership the
    /// container's uid map wants; nothing pointed at it.
    ///
    /// The `chown_tree(…, USERNS_UID_BASE)` that used to follow the copy is gone,
    /// and it never did anything: `lchown` to uid 100000 from an unprivileged uid is
    /// EPERM, and `lchown_tree` discards the error. Measured — both the extracted
    /// layers and every flat rootfs on this host are uniformly `1000:1000`. They
    /// work because the rootless map is `0 <euid> 1`, so uid 0 INSIDE the namespace
    /// IS the invoking uid on the host, and the files already read as `root` to the
    /// container. That is also what lets one extracted layer serve every container.
    ///
    /// `ephemeral` is a container whose write layer is discarded when it exits
    /// (`--rm`): its overlay is mounted `volatile` (ADR-0056), so its exit does
    /// not wait for everything dirty on the host filesystem.
    pub fn prepare_container_rootfs(
        &self,
        img: &Image,
        id: &str,
        ephemeral: bool,
    ) -> Result<PathBuf> {
        if delonix_node::is_rootless() {
            // Does not mount — an unprivileged `mount(2)` on the host is EPERM. The
            // mount happens inside the clone, where we own the user namespace.
            self.prepare_overlay(img, id, ephemeral)
        } else {
            self.mount_rootfs_with(img, id, ephemeral)
        }
    }

    /// The rootfs path of a container that was ALREADY prepared, across the three
    /// layouts this engine has on disk, or `None` when nothing was prepared.
    ///
    /// The order matters and is not arbitrary: the overlay marker is checked FIRST
    /// because a container can carry both shapes at once — a flat `rootfs/` written
    /// by a pre-overlay binary keeps living next to the `merged/` a newer `run`
    /// would use, and picking the stale copy would start the container against a
    /// tree that no longer receives its writes.
    ///
    /// 1. `overlay-lowers` present → `merged/` (rootless overlay; the mount itself
    ///    happens inside the container's clone, so this path is an empty directory
    ///    out here and that is expected).
    /// 2. `rootfs/` present → the legacy rootless flat copy. Kept working on
    ///    purpose: containers created by an older binary must survive the upgrade.
    /// 3. `merged/` present → root mode, where the overlay is mounted on the host.
    pub fn existing_rootfs_path(&self, id: &str) -> Option<PathBuf> {
        let base = self.container_dir(id);
        if base.join(Self::LOWERS_FILE).exists() {
            return Some(base.join("merged"));
        }
        for cand in ["rootfs", "merged"] {
            let p = base.join(cand);
            if p.exists() {
                return Some(p);
            }
        }
        None
    }

    /// Does a (recursive) `chown` of the container's write layer (upper+work)
    /// to `uid:gid`. Needed with a user namespace: the container's root
    /// (mapped to `uid` on the host) needs to own its write layer.
    pub fn chown_writable(&self, container_id: &str, uid: u32, gid: u32) -> Result<()> {
        let base = self.container_dir(container_id);
        for sub in ["upper", "work"] {
            chown_recursive(&base.join(sub), uid, gid)?;
        }
        Ok(())
    }

    /// Unmounts a container's overlay and removes its write layer.
    pub fn unmount_rootfs(&self, container_id: &str) -> Result<()> {
        let base = self.container_dir(container_id);
        let merged = base.join("merged");
        if merged.exists() {
            let _ = umount2(&merged, MntFlags::MNT_DETACH);
        }
        // ROOTLESS OVERLAY: `upper/` is the container's PERSISTENT state — it holds
        // every write the container made, and is exactly what the flat `rootfs/`
        // used to hold. Deleting it on `stop` would make a restart come back with
        // the bare image, silently losing the container's data. Only the mountpoint
        // and the overlay's own bookkeeping directory are scratch.
        //
        // The check is the LOWERS file and not `upper/`: `mount_rootfs` (root mode)
        // also creates an `upper/`, and there the whole directory is scratch —
        // reading the marker keeps the two models apart instead of guessing from a
        // directory both of them happen to make.
        if base.join(Self::LOWERS_FILE).exists() {
            for d in ["merged", "work"] {
                let _ = std::fs::remove_dir_all(base.join(d));
            }
        }
        // ROOTLESS FLAT (legacy): `rootfs/` is the container's PERSISTENT state (reused on
        // restart, preserves the writes — like Docker). On `stop`/cleanup do NOT
        // delete it; clean only the overlay's scratch directories (root model). The
        // definitive destroy is `remove_container_dir` (called by `rm`).
        else if base.join("rootfs").exists() {
            for d in ["merged", "upper", "work"] {
                let _ = std::fs::remove_dir_all(base.join(d));
            }
        } else {
            let _ = std::fs::remove_dir_all(&base);
        }
        Ok(())
    }

    /// Removes the ENTIRE container directory (incl. the flat `rootfs/`). Use in `rm`
    /// (definitive destroy), unlike `unmount_rootfs` (stop, which preserves).
    /// **Reports failure instead of swallowing it.** This used to be a bare
    /// `let _ = remove_dir_all(...)`, and that silence hid a real leak for a
    /// long time: on the custom-network path a removed container left its whole
    /// flat rootfs behind — measured at 39 MiB for a `redis:7-alpine`, ~1.2 GiB
    /// per 30 containers — while `rm` reported success and the record was gone,
    /// so nothing anywhere pointed at the orphan. It is the same shape as the
    /// disk-pressure incident that once taunted a kubelet with 49 orphan
    /// rootfs directories.
    ///
    /// Returns whether the directory is gone. **Says nothing on failure**, on
    /// purpose: the caller has a mapped-userns fallback that usually succeeds
    /// right after (`cmd::container::purge_container_dir`), and a warning
    /// printed here would announce a leak that is about to be cleaned up — the
    /// dishonest reporting this engine treats as its worst class of bug, just
    /// pointing the other way. Only the caller knows the final outcome, so only
    /// the caller speaks.
    pub fn remove_container_dir(&self, container_id: &str) -> bool {
        let dir = self.container_dir(container_id);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => true,
            // Already gone is success, not failure.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    /// Path of a container's directory (`<root>/containers/<id>`). So `rm`
    /// can remove it in a mapped userns (subuid files) via the runtime.
    pub fn container_path(&self, container_id: &str) -> PathBuf {
        self.container_dir(container_id)
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_layer_flat, extract_layer, publish_layer_dir};

    /// Regression: a layer with a READ-ONLY directory (mode 0555, e.g.
    /// `/usr/lib64`) and files inside it. In ROOTLESS, `unpack_in` created the
    /// dir 0555 and then could NOT write the children (silent
    /// PermissionDenied) → bash/glibc disappeared. The fix ensures the dir is writable by the
    /// owner. Assertion independent of the uid: the dir must end up with the write bit
    /// AND the file inside it must exist.
    #[test]
    fn flat_extract_writes_into_readonly_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            // dir "ro/" with mode 0555 (read+execute, no write)
            let mut dh = tar::Header::new_gnu();
            dh.set_entry_type(tar::EntryType::Directory);
            dh.set_size(0);
            dh.set_mode(0o555);
            dh.set_cksum();
            b.append_data(&mut dh, "ro/", std::io::empty()).unwrap();
            // file INSIDE the read-only dir (like glibc in /usr/lib64)
            let content = b"glibc";
            let mut fh = tar::Header::new_gnu();
            fh.set_size(content.len() as u64);
            fh.set_mode(0o644);
            fh.set_cksum();
            b.append_data(&mut fh, "ro/libc.so.6", &content[..])
                .unwrap();
            b.finish().unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        apply_layer_flat(&buf, dir).unwrap();
        let extracted = dir.join("ro/libc.so.6").exists();
        let mode = std::fs::metadata(dir.join("ro"))
            .unwrap()
            .permissions()
            .mode();
        // Writable again BEFORE the asserts: on a regression `ro/` keeps 0555
        // and the guard could not remove what is inside it.
        let _ = std::fs::set_permissions(dir.join("ro"), std::fs::Permissions::from_mode(0o755));
        assert!(
            extracted,
            "ficheiro dentro de directório read-only tem de ser extraído (bug rootless)"
        );
        assert!(
            mode & 0o200 != 0,
            "o directório tem de ficar gravável pelo dono (fix)"
        );
        tmp.close().unwrap();
    }

    /// Regression B.3 (Kind): a `0o644` directory (write WITHOUT execute — e.g.
    /// `/etc/containerd` in kindest/node) blocks the creation of files inside it
    /// in rootless. The fix must also ensure the EXECUTE bit.
    #[test]
    fn flat_extract_writes_into_writable_but_nonexec_dir() {
        use std::os::unix::fs::PermissionsExt;
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            let mut dh = tar::Header::new_gnu();
            dh.set_entry_type(tar::EntryType::Directory);
            dh.set_size(0);
            dh.set_mode(0o644); // rw-r--r-- (without x) — the /etc/containerd case
            dh.set_cksum();
            b.append_data(&mut dh, "cfgdir/", std::io::empty()).unwrap();
            let content = b"version = 2\n";
            let mut fh = tar::Header::new_gnu();
            fh.set_size(content.len() as u64);
            fh.set_mode(0o644);
            fh.set_cksum();
            b.append_data(&mut fh, "cfgdir/config.toml", &content[..])
                .unwrap();
            b.finish().unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        apply_layer_flat(&buf, dir).unwrap();
        let extracted = dir.join("cfgdir/config.toml").exists();
        let mode = std::fs::metadata(dir.join("cfgdir"))
            .unwrap()
            .permissions()
            .mode();
        // Same as above: without w+x on `cfgdir/` the guard cannot empty it.
        let _ =
            std::fs::set_permissions(dir.join("cfgdir"), std::fs::Permissions::from_mode(0o755));
        assert!(
            extracted,
            "ficheiro num dir 0644 (sem x) tem de ser extraído (regressão Kind/containerd)"
        );
        assert_eq!(mode & 0o300, 0o300, "o dir tem de ficar com w+x do dono");
        tmp.close().unwrap();
    }

    /// Builds a tar with one file and returns the bytes.
    fn tar_with_file(name: &str, content: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            b.append_data(&mut header, name, content).unwrap();
            b.finish().unwrap();
        }
        buf
    }

    /// DC-1/V1 companion to the overlay test in `owners.rs`: the flat/bundle
    /// whiteout path resists the same symlink-escape, now through the SAME shared
    /// `scoped_resolve` guard the overlay path uses (this path used to rely on a
    /// bespoke canonicalize + `starts_with`; the refactor must not weaken it). A
    /// layer `[symlink foo -> <outside>, whiteout foo/.wh.x]` must leave the file
    /// beyond the bundle intact.
    #[test]
    fn a_flat_whiteout_cannot_escape_the_bundle_through_a_planted_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("bundle");
        std::fs::create_dir_all(&dest).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("x");
        std::fs::write(&victim, b"keep me").unwrap();

        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        b.append_link(&mut h, "foo", &outside).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        h.set_size(0);
        b.append_data(&mut h, "foo/.wh.x", &[][..]).unwrap();
        let data = b.into_inner().unwrap();

        apply_layer_flat(&data, &dest).unwrap();
        assert!(
            victim.exists(),
            "flat whiteout escaped the bundle and deleted the file outside it"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
    }

    /// Coverage guard for `ensure_layers`'s actual extraction path (bulk
    /// `tar::Archive::unpack()`, via `extract_layer` — NOT `apply_layer_flat`,
    /// which `export_rootfs`/the flat bundle path uses). Confirms it is NOT
    /// the read-only-dir bug the two regressions above fixed on the flat
    /// path: `tar`'s bulk `unpack()` already defers directory permissions
    /// until every entry underneath is written, so `extract_layer` itself
    /// was never broken this way. (Investigated live on a real
    /// `kindest/node:v1.34.0` failure — the actual bug turned out to be one
    /// layer down, in how `ensure_layers` PUBLISHES what this function
    /// extracts: see `publish_layer_dir`'s tests below.)
    #[test]
    fn extract_layer_handles_readonly_dirs_via_tars_deferred_permissions() {
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            let mut dh = tar::Header::new_gnu();
            dh.set_entry_type(tar::EntryType::Directory);
            dh.set_size(0);
            dh.set_mode(0o555); // r-xr-xr-x, no write — e.g. /usr/lib64
            dh.set_cksum();
            b.append_data(&mut dh, "ro/", std::io::empty()).unwrap();
            let content = b"glibc";
            let mut fh = tar::Header::new_gnu();
            fh.set_size(content.len() as u64);
            fh.set_mode(0o644);
            fh.set_cksum();
            b.append_data(&mut fh, "ro/libc.so.6", &content[..])
                .unwrap();
            b.finish().unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        extract_layer(&buf, dir).unwrap();
        let survived = dir.join("ro/libc.so.6").exists();
        // `extract_layer` restores the layer's 0555 on `ro/` once its children
        // are in, and nothing can unlink a file from a directory without the
        // write bit: the old `remove_dir_all(..).ok()` failed here on every run
        // and left the whole tree behind. Writable again BEFORE the assert, so
        // the guard also removes it when the assert fails.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir.join("ro"), std::fs::Permissions::from_mode(0o755));
        assert!(
            survived,
            "ficheiro dentro de directório read-only tem de sobreviver a `extract_layer` \
             (o caminho que `ensure_layers`/`prepare_overlay`/`mount_rootfs` realmente usa) — \
             não só a `apply_layer_flat`"
        );
        tmp.close().unwrap();
    }

    /// THE bug, isolated: `rename(2)` refuses to land a directory on top of a
    /// non-empty one (`ENOTEMPTY`) — verified directly against this host's
    /// kernel before writing this fix. `ensure_layers`'s old one-line publish
    /// (`std::fs::rename(&tmp, &dir).is_err()` → discard `tmp` on ANY
    /// failure, ENOTEMPTY included) treated that failure exactly like "someone
    /// else already published" and threw away the fresh, correct extraction —
    /// forever, since the stale `dir` it fell back to never gets a chance to
    /// be replaced on a LATER call either. Measured live: a real
    /// `kindest/node:v1.34.0` layer stuck at 3 entries (no `/usr`, no `/bin`)
    /// for weeks this way — every `container run` re-extracted correctly and
    /// silently discarded it, no error, `ls`-provable from outside the
    /// engine.
    /// A layer path is named by a mount only as a whole component.
    #[test]
    fn a_mount_table_names_a_layer_only_whole() {
        let mi = "88 70 0:50 / /merged rw - overlay overlay rw,lowerdir=/s/layers/abc:/s/layers/def,upperdir=/s/u\n";
        assert!(super::mountinfo_names(mi, "/s/layers/abc"));
        assert!(super::mountinfo_names(mi, "/s/layers/def"));
        assert!(!super::mountinfo_names(mi, "/s/layers/ab"));
        assert!(!super::mountinfo_names(mi, "/s/layers/xyz"));
    }

    #[test]
    fn publish_layer_dir_replaces_a_stale_dir_with_no_marker() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path();

        // The stale, pre-existing `dir`: has content, but never got a valid
        // `.extracted` marker — a partial extraction from a crashed run, or
        // (as measured) content an older, buggy extractor left behind.
        let dir = root.join("layerhash");
        std::fs::create_dir_all(dir.join("kind")).unwrap();
        std::fs::write(dir.join("kind/stale-marker"), b"old").unwrap();
        assert!(!dir.join(".extracted").exists());

        // The fresh, correct re-extraction, in its own tmp dir — same shape
        // `ensure_layers` produces before calling us.
        let tmp = root.join(".layerhash.1234.tmp");
        std::fs::create_dir_all(tmp.join("usr/local/bin")).unwrap();
        std::fs::write(tmp.join("usr/local/bin/entrypoint"), b"#!/bin/sh\n").unwrap();
        std::fs::write(tmp.join(".extracted"), b"ok").unwrap();

        publish_layer_dir(&tmp, &dir).expect("publish must replace the stale dir");

        assert!(
            dir.join("usr/local/bin/entrypoint").exists(),
            "the fresh extraction must win — this is exactly what a real \
             `kindest/node` container needs to exec"
        );
        assert!(
            dir.join(".extracted").exists(),
            "the published dir must carry the marker, so the NEXT `ensure_layers` \
             call trusts it instead of re-extracting every time"
        );
        assert!(
            !dir.join("kind/stale-marker").exists(),
            "the stale content must be GONE, not merged with the fresh extraction"
        );
        assert!(
            !tmp.exists(),
            "the source tmp dir is consumed by the rename"
        );
    }

    /// Several publishers of ONE layer race `publish_layer_dir`, as the
    /// containers of a pod do when they mount a freshly pulled image together.
    /// Every one of them holds a correct, marked extraction of the same blob, so
    /// every one must succeed. With three or more, one publisher's
    /// `rename(tmp, dir)` met ENOTEMPTY against a peer's copy, and before it
    /// looked, a third had displaced that copy: it found `dir` vacant, took that
    /// for "no valid layer here" and returned the ENOTEMPTY. Measured on the
    /// develop at 66a9d803d: the `ensure_layers` test below failed 3 runs in 20
    /// with `DirectoryNotEmpty`, and this one failed 9 runs in 10.
    #[test]
    fn concurrent_publishers_of_one_layer_all_succeed() {
        const PUBLISHERS: usize = 6;
        for round in 0..200 {
            let base = tempfile::tempdir().unwrap();
            let root = base.path();
            let dir = root.join("layerhash");
            let tmps: Vec<_> = (0..PUBLISHERS)
                .map(|i| {
                    let tmp = root.join(format!(".layerhash.{i}.tmp"));
                    std::fs::create_dir_all(tmp.join("usr/bin")).unwrap();
                    std::fs::write(tmp.join("usr/bin/tool"), b"same blob").unwrap();
                    super::write_layer_marker(&tmp).unwrap();
                    tmp
                })
                .collect();
            let start = std::sync::Barrier::new(PUBLISHERS);
            std::thread::scope(|scope| {
                let handles: Vec<_> = tmps
                    .iter()
                    .map(|tmp| {
                        let (dir, start) = (&dir, &start);
                        scope.spawn(move || {
                            start.wait();
                            publish_layer_dir(tmp, dir)
                        })
                    })
                    .collect();
                for h in handles {
                    if let Err(e) = h.join().unwrap() {
                        panic!("round {round}: a publisher of a correct copy failed: {e}");
                    }
                }
            });
            assert!(super::layer_is_current(&dir), "round {round}");
            assert_eq!(
                std::fs::read(dir.join("usr/bin/tool")).unwrap(),
                b"same blob",
                "round {round}"
            );
            let left: Vec<String> = std::fs::read_dir(root)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n != "layerhash")
                .collect();
            assert!(
                left.is_empty(),
                "round {round}: no scratch or displaced copy may be left: {left:?}"
            );
        }
    }

    /// The ordinary case (no prior `dir` at all) must keep working exactly as
    /// before — this is the path every FIRST extraction of an image takes.
    #[test]
    fn publish_layer_dir_handles_a_dir_that_never_existed() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path();

        let dir = root.join("layerhash");
        let tmp = root.join(".layerhash.1234.tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("file.txt"), b"content").unwrap();

        publish_layer_dir(&tmp, &dir).expect("publish must succeed when dir never existed");
        assert!(dir.join("file.txt").exists());
        assert!(!tmp.exists());
    }

    #[test]
    fn extracts_zstd_and_gzip_layers() {
        let tar = tar_with_file("hello.txt", b"camada");
        let zstd_bytes = zstd::encode_all(&tar[..], 0).unwrap();
        assert_eq!(&zstd_bytes[..4], &[0x28, 0xb5, 0x2f, 0xfd]); // zstd magic

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("layer");
        std::fs::create_dir_all(&dir).unwrap();
        extract_layer(&zstd_bytes, &dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("hello.txt")).unwrap(),
            "camada"
        );

        // the gzip path still works
        let mut gz = Vec::new();
        {
            use std::io::Write;
            let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
            enc.write_all(&tar).unwrap();
            enc.finish().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        extract_layer(&gz, &dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("hello.txt")).unwrap(),
            "camada"
        );
    }
}

#[cfg(test)]
mod parallel_extract_tests {
    use crate::image::{Image, ImageConfig, ImageStore};

    fn layer(name: &str, content: &[u8]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(content.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, name, content).unwrap();
        let tar = b.into_inner().unwrap();
        let mut gz = Vec::new();
        {
            use std::io::Write;
            let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
            enc.write_all(&tar).unwrap();
            enc.finish().unwrap();
        }
        gz
    }

    /// A gzipped layer holding exactly the given tar entries, built by the caller.
    fn gz_layer(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        build(&mut b);
        let tar = b.into_inner().unwrap();
        let mut gz = Vec::new();
        {
            use std::io::Write;
            let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
            enc.write_all(&tar).unwrap();
            enc.finish().unwrap();
        }
        gz
    }

    /// C1 of the 2026-12-02 production review: a layer whose `.extracted`
    /// entry is a symlink to a host file must not get that file written. Before
    /// the fix, `ensure_layers` returned `Ok` and the host file held `2`.
    #[test]
    fn a_layer_cannot_redirect_the_marker_onto_a_host_file() {
        let (s, _tmp) = store();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, b"HOST DATA").unwrap();
        let gz = gz_layer(|b| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, ".extracted", &victim).unwrap();
            let mut f = tar::Header::new_gnu();
            f.set_size(2);
            f.set_mode(0o644);
            b.append_data(&mut f, "app.txt", &b"ok"[..]).unwrap();
        });
        let d = s.cas().write(&gz).unwrap();
        let dirs = s.ensure_layers(&image(vec![d])).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"HOST DATA");
        let marker = dirs[0].join(".extracted");
        assert!(std::fs::symlink_metadata(&marker)
            .unwrap()
            .file_type()
            .is_file());
        assert_eq!(std::fs::read(&marker).unwrap(), super::LAYER_EPOCH);
        assert_eq!(std::fs::read(dirs[0].join("app.txt")).unwrap(), b"ok");
    }

    /// A layer may also carry a DIRECTORY named `.extracted`; the marker still
    /// ends up a regular file and the layer is usable.
    #[test]
    fn a_marker_directory_in_the_layer_is_replaced_by_the_marker() {
        let (s, _tmp) = store();
        let gz = gz_layer(|b| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            h.set_mode(0o755);
            b.append_data(&mut h, ".extracted/", std::io::empty())
                .unwrap();
            let mut f = tar::Header::new_gnu();
            f.set_size(1);
            f.set_mode(0o644);
            b.append_data(&mut f, ".extracted/x", &b"x"[..]).unwrap();
        });
        let d = s.cas().write(&gz).unwrap();
        let dirs = s.ensure_layers(&image(vec![d])).unwrap();
        let marker = dirs[0].join(".extracted");
        assert!(std::fs::symlink_metadata(&marker)
            .unwrap()
            .file_type()
            .is_file());
        assert!(super::layer_is_current(&dirs[0]));
    }

    /// A layer published by an engine BEFORE the fix may hold a symlink
    /// marker; it is not trusted, so the layer is extracted again.
    #[test]
    fn a_symlink_marker_is_never_current() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, super::LAYER_EPOCH).unwrap();
        let layer = dir.path().join("layer");
        std::fs::create_dir(&layer).unwrap();
        std::os::unix::fs::symlink(&target, layer.join(".extracted")).unwrap();
        assert!(!super::layer_is_current(&layer));
        std::fs::remove_file(layer.join(".extracted")).unwrap();
        std::fs::write(layer.join(".extracted"), super::LAYER_EPOCH).unwrap();
        assert!(super::layer_is_current(&layer));
    }

    fn store() -> (ImageStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (ImageStore::open(dir.path()).unwrap(), dir)
    }

    /// C5: a root-mode `start` reuses the layers recorded at creation, and only
    /// falls back to resolving the image when there is no usable record — never
    /// to a mount on a stack that lost a layer.
    #[test]
    fn a_recorded_root_stack_is_reused_only_while_every_layer_exists() {
        let (s, _d) = store();
        assert!(s.remount_recorded_rootfs("c1").is_none(), "no record");
        let base = s.root().join("containers").join("c1");
        std::fs::create_dir_all(&base).unwrap();
        let gone = s.root().join("layers").join("deadbeef");
        std::fs::write(
            base.join(ImageStore::ROOT_LOWERS_FILE),
            format!("{}\n", gone.display()),
        )
        .unwrap();
        assert!(
            s.remount_recorded_rootfs("c1").is_none(),
            "a recorded layer that is gone falls back to the image"
        );
    }

    fn image(layers: Vec<String>) -> Image {
        Image {
            id: "sha256:img".into(),
            repo_tags: vec![],
            layers,
            config: ImageConfig::default(),
            created_unix: 0,
        }
    }

    fn scratch_left(root: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(root.join("layers"))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.ends_with(".tmp"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Six layers, one of them listed twice: every directory comes back in the
    /// image's order (the overlay's `lowerdir` is built from it), each holds
    /// its own layer's file, and no scratch directory is left behind.
    #[test]
    fn parallel_extraction_keeps_the_image_order_and_each_layers_content() {
        let (s, tmp) = store();
        let root = tmp.path();
        let mut digests = Vec::new();
        for i in 0..6 {
            let d = s
                .cas()
                .write(&layer(
                    &format!("f{i}.txt"),
                    format!("layer {i}").as_bytes(),
                ))
                .unwrap();
            digests.push(d);
        }
        digests.push(digests[1].clone());
        let dirs = s.ensure_layers(&image(digests.clone())).unwrap();
        assert_eq!(dirs.len(), 7);
        for (i, (d, dir)) in digests.iter().zip(&dirs).enumerate() {
            assert!(dir.ends_with(crate::cas::strip(d)), "position {i}");
            let n = if i == 6 { 1 } else { i };
            assert_eq!(
                std::fs::read_to_string(dir.join(format!("f{n}.txt"))).unwrap(),
                format!("layer {n}")
            );
            assert!(dir.join(".extracted").exists());
        }
        assert!(scratch_left(root).is_empty(), "{:?}", scratch_left(root));
    }

    /// Two containers of one pod mount the SAME freshly-cached image at once:
    /// `ensure_layers` runs concurrently and both extract the same missing
    /// digests. The scratch name must discriminate the two attempts — a shared
    /// `.{hex}.{pid}.tmp` let one remove or rename the other's half-written
    /// directory, failing its unpack ("failed to unpack .../.<hash>.<pid>.tmp").
    /// Both must finish, every layer must land current, and nothing may be left
    /// behind. Repeated so the race has room to show.
    #[test]
    fn concurrent_ensure_layers_of_one_image_do_not_trample_each_others_scratch() {
        for _ in 0..24 {
            let (s, tmp) = store();
            let root = tmp.path();
            let mut digests = Vec::new();
            for i in 0..5 {
                digests.push(
                    s.cas()
                        .write(&layer(
                            &format!("f{i}.txt"),
                            format!("layer {i}").as_bytes(),
                        ))
                        .unwrap(),
                );
            }
            let img = image(digests.clone());
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..4)
                    .map(|_| scope.spawn(|| s.ensure_layers(&img)))
                    .collect();
                for h in handles {
                    let dirs = h.join().unwrap().expect("concurrent ensure_layers failed");
                    assert_eq!(dirs.len(), 5);
                }
            });
            for (i, d) in digests.iter().enumerate() {
                let dir = root.join("layers").join(crate::cas::strip(d));
                assert_eq!(
                    std::fs::read_to_string(dir.join(format!("f{i}.txt"))).unwrap(),
                    format!("layer {i}")
                );
                assert!(dir.join(".extracted").exists());
            }
            assert!(scratch_left(root).is_empty(), "{:?}", scratch_left(root));
        }
    }

    /// ADR-0056: an ephemeral container's overlay carries the `volatile` marker,
    /// and preparing the same container again as a kept one REMOVES it — a
    /// stale marker would mount a kept container's write layer without syncs.
    #[test]
    fn the_volatile_marker_follows_the_last_preparation() {
        let (s, tmp) = store();
        let root = tmp.path();
        let d = s.cas().write(&layer("a.txt", b"a")).unwrap();
        let img = image(vec![d]);
        let marker = root
            .join("containers")
            .join("c1")
            .join(ImageStore::VOLATILE_FILE);
        s.prepare_overlay(&img, "c1", true).unwrap();
        assert!(
            marker.exists(),
            "an ephemeral container must be marked volatile"
        );
        s.prepare_overlay(&img, "c1", false).unwrap();
        assert!(
            !marker.exists(),
            "a kept container must not inherit the marker"
        );
        s.prepare_overlay(&img, "c2", false).unwrap();
        assert!(!root
            .join("containers/c2")
            .join(ImageStore::VOLATILE_FILE)
            .exists());
    }

    /// A layer that does not decompress fails the call, is not marked
    /// extracted, and leaves no scratch directory; the next call tries again.
    #[test]
    fn a_broken_layer_fails_and_leaves_nothing_half_done() {
        let (s, tmp) = store();
        let root = tmp.path();
        let good = s.cas().write(&layer("ok.txt", b"ok")).unwrap();
        let mut bad = layer("bad.txt", b"bad");
        let n = bad.len();
        bad.truncate(n / 2);
        let bad = s.cas().write(&bad).unwrap();
        let err = s.ensure_layers(&image(vec![good.clone(), bad.clone()]));
        assert!(err.is_err());
        let bad_dir = root.join("layers").join(crate::cas::strip(&bad));
        assert!(!bad_dir.join(".extracted").exists());
        assert!(scratch_left(root).is_empty(), "{:?}", scratch_left(root));
    }

    /// F-1 regression — whiteout cache poisoning across an upgrade. A layer
    /// cached by an OLDER engine (its `.extracted` marker predates the current
    /// [`LAYER_EPOCH`]) is NOT reused: `ensure_layers` re-extracts it from the
    /// immutable blob, so a since-fixed on-disk defect — e.g. an OCI `.wh.`
    /// whiteout left as a regular file — is healed on next use instead of
    /// surviving the binary upgrade verbatim.
    #[test]
    fn a_layer_from_an_older_epoch_is_reextracted_not_reused() {
        let (s, tmp) = store();
        let root = tmp.path();
        let d = s.cas().write(&layer("real.txt", b"real")).unwrap();
        let dir = root.join("layers").join(crate::cas::strip(&d));
        std::fs::create_dir_all(&dir).unwrap();
        // The directory as an older, buggy engine left it: the OLD marker
        // token, a `.wh.` whiteout leaked as a regular file, and a file that
        // is not in the blob at all.
        std::fs::write(dir.join(".extracted"), b"ok").unwrap();
        std::fs::write(dir.join(".wh.poison"), b"leaked").unwrap();
        std::fs::write(dir.join("stale.txt"), b"stale").unwrap();

        let dirs = s.ensure_layers(&image(vec![d])).unwrap();
        assert_eq!(dirs.len(), 1);
        // Re-extracted from the blob: its file is present, the planted cruft is
        // gone, and the marker now records the current epoch.
        assert_eq!(
            std::fs::read_to_string(dir.join("real.txt")).unwrap(),
            "real"
        );
        assert!(
            !dir.join(".wh.poison").exists(),
            "a leaked whiteout survived the upgrade"
        );
        assert!(
            !dir.join("stale.txt").exists(),
            "stale content survived the upgrade"
        );
        assert_eq!(
            std::fs::read(dir.join(".extracted")).unwrap(),
            crate::overlay::LAYER_EPOCH
        );
        assert!(scratch_left(root).is_empty(), "{:?}", scratch_left(root));
    }

    /// A layer whose single file belongs to `uid:gid`.
    fn layer_owned(name: &str, uid: u64, gid: u64) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_mode(0o644);
        h.set_uid(uid);
        h.set_gid(gid);
        b.append_data(&mut h, name, &b"x"[..]).unwrap();
        b.into_inner().unwrap()
    }

    /// ADR-0062 for a container the flat→overlay migration converted: the index
    /// is recorded for the COMMITTED overlay and refused for anything else.
    ///
    /// The migration is the only moment such a container can get one — its flat
    /// tree never carried the owners and never had an index — and the gate is
    /// what keeps a migration that declined, or one that reverted, from leaving
    /// an index beside a flat `rootfs/` for the next start to apply to the
    /// container's own tree.
    #[test]
    fn an_owners_index_is_recorded_only_once_the_migration_has_committed() {
        let (s, tmp) = store();
        let d = s
            .cas()
            .write(&layer_owned("srv/app.conf", 101, 102))
            .unwrap();
        let img = image(vec![d]);
        let base = tmp.path().join("containers/legacy");
        std::fs::create_dir_all(base.join("upper")).unwrap();

        // Mid-migration, or a migration that gave up: still flat, no index.
        assert!(!s.record_container_owners(&img, "legacy").unwrap());
        assert!(!base.join(ImageStore::OWNERS_FILE).exists());

        // The commit point, as `__ovlmigrate` renames it into place.
        std::fs::write(base.join(ImageStore::LOWERS_FILE), b"/layers/x").unwrap();
        assert!(s.record_container_owners(&img, "legacy").unwrap());
        let bytes = std::fs::read(base.join(ImageStore::OWNERS_FILE)).unwrap();
        let owners = delonix_compute::owners::decode(&bytes);
        assert_eq!(owners.len(), 1, "{owners:?}");
        assert_eq!(owners[0].path, std::path::Path::new("srv/app.conf"));
        assert_eq!((owners[0].uid, owners[0].gid), (101, 102));
        // Nothing marks them applied here: that is the init's to write, once.
        assert!(!base.join("overlay-owners.applied").exists());
    }

    /// The index handed to a container that has ALREADY LIVED names only what
    /// the flat unpack left untouched.
    ///
    /// Since PR #886 the init applies the index whatever uid the container's
    /// first process has, so every path named here is chowned to the image's
    /// ids on the next start — and the init then marks it applied, which makes
    /// the overwrite permanent and unrepeatable. A path the operator chowned
    /// inside the container must therefore never reach the index, while a path
    /// the container never touched still must, or the migration loses the gain
    /// it exists for.
    ///
    /// `var/lib/app/data` stands for the operator's `chown`: as root the test
    /// sets it to `201:202`, and as a normal user creating it is already enough
    /// — either way its owner is not `0:0`, which is the whole signal.
    #[test]
    fn a_path_the_container_owns_is_left_out_of_the_recorded_index() {
        use std::os::unix::fs::MetadataExt;
        let (s, tmp) = store();
        let untouched = s
            .cas()
            .write(&layer_owned("srv/app.conf", 101, 102))
            .unwrap();
        let claimed = s
            .cas()
            .write(&layer_owned("var/lib/app/data", 201, 202))
            .unwrap();
        let img = image(vec![untouched, claimed]);
        let base = tmp.path().join("containers/legacy");
        std::fs::create_dir_all(base.join("upper/var/lib/app")).unwrap();
        std::fs::write(base.join(ImageStore::LOWERS_FILE), b"/layers/x").unwrap();

        // The operator's chown, surviving in the write layer. `srv/app.conf` is
        // deliberately NOT in `upper/`: the lower serves it, root-owned, and it
        // is the entry the migration must still record.
        let claimed_path = base.join("upper/var/lib/app/data");
        std::fs::write(&claimed_path, b"operator data").unwrap();
        let _ = std::os::unix::fs::lchown(&claimed_path, Some(201), Some(202));
        let m = std::fs::symlink_metadata(&claimed_path).unwrap();
        assert!(
            m.uid() != 0 || m.gid() != 0,
            "the fixture must be owned by somebody, or this test proves nothing"
        );

        assert!(s.record_container_owners(&img, "legacy").unwrap());
        let bytes = std::fs::read(base.join(ImageStore::OWNERS_FILE)).unwrap();
        let owners = delonix_compute::owners::decode(&bytes);
        let paths: Vec<_> = owners
            .iter()
            .map(|o| o.path.display().to_string())
            .collect();
        assert_eq!(
            paths,
            vec!["srv/app.conf".to_string()],
            "the claimed path must not be in the index"
        );
        assert_eq!((owners[0].uid, owners[0].gid), (101, 102));
    }
}

/// The unpack ceilings, measured through the real extraction paths with tiny
/// limits so no test writes more than a few MiB. Each refusal test fails if the
/// limit it covers is reverted: without it the "bomb" unpacks without complaint.
#[cfg(test)]
mod layer_limit_tests {
    use super::{apply_layer_flat_limited, extract_layer_limited, scan_layer_owners_limited};
    use crate::owners::LayerLimits;
    use crate::Error;
    use std::io::Read;

    const MIB: u64 = 1 << 20;

    /// A tar holding one zero-filled file of `bytes`.
    fn tar_with_zeros(bytes: u64) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        h.set_size(bytes);
        b.append_data(&mut h, "bomb", std::io::repeat(0).take(bytes))
            .unwrap();
        b.into_inner().unwrap()
    }

    /// A tar of `n` empty regular files.
    fn tar_of_empty_files(n: usize) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for i in 0..n {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(0);
            b.append_data(&mut h, format!("f{i}"), std::io::empty())
                .unwrap();
        }
        b.into_inner().unwrap()
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn zstd(data: &[u8]) -> Vec<u8> {
        zstd::encode_all(data, 0).unwrap()
    }

    /// The three layer encodings the extraction accepts.
    fn encodings(tar: &[u8]) -> [(&'static str, Vec<u8>); 3] {
        [
            ("gzip", gzip(tar)),
            ("zstd", zstd(tar)),
            ("plain", tar.to_vec()),
        ]
    }

    fn limits(max_bytes: u64, max_entries: u64) -> LayerLimits {
        LayerLimits {
            max_bytes,
            max_entries,
        }
    }

    /// The error a refused layer must carry: the stable typed variant, with its
    /// dictionary number, naming which ceiling was hit.
    fn assert_limit(err: Error, needle: &str) {
        match &err {
            Error::LayerLimit(msg) => assert!(msg.contains(needle), "{msg}"),
            other => panic!("expected the typed layer-limit error, got {other:?}"),
        }
        assert_eq!(err.number(), 1418);
    }

    /// A few MiB of compressed bytes that expand to far more than the ceiling are
    /// refused WHILE streaming: the file on disk never gets past the ceiling, in
    /// all three encodings.
    #[test]
    fn a_layer_that_expands_beyond_the_byte_limit_is_refused() {
        let tar = tar_with_zeros(16 * MIB);
        for (name, blob) in encodings(&tar) {
            let tmp = tempfile::tempdir().unwrap();
            let err = extract_layer_limited(&blob[..], tmp.path(), limits(MIB, u64::MAX))
                .expect_err(&format!("{name}: 16 MiB of zeros passed a 1 MiB ceiling"));
            assert_limit(err, "uncompressed");
            let written = std::fs::metadata(tmp.path().join("bomb"))
                .map(|m| m.len())
                .unwrap_or(0);
            assert!(
                written <= MIB,
                "{name}: {written} bytes reached the disk past a {MIB}-byte ceiling"
            );
        }
        // The point of the exercise: the compressed blob really is small.
        assert!(gzip(&tar).len() < 64 * 1024);
        assert!(zstd(&tar).len() < 64 * 1024);
    }

    /// The inode-exhaustion variant: zero-length entries slip under any byte
    /// ceiling, so the entry count has to stop them.
    #[test]
    fn a_layer_with_too_many_entries_is_refused() {
        let tar = tar_of_empty_files(500);
        for (name, blob) in encodings(&tar) {
            let tmp = tempfile::tempdir().unwrap();
            let err = extract_layer_limited(&blob[..], tmp.path(), limits(u64::MAX, 50))
                .expect_err(&format!("{name}: 500 entries passed a 50-entry ceiling"));
            assert_limit(err, "entries");
            assert!(tmp.path().join("f0").exists());
            assert!(
                !tmp.path().join("f100").exists(),
                "{name}: entries past the ceiling were written"
            );
        }
    }

    /// The header-only pass over an older layer is bounded the same way.
    #[test]
    fn scanning_a_layer_is_bounded_too() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = gzip(&tar_with_zeros(16 * MIB));
        let err = scan_layer_owners_limited(&bytes[..], tmp.path(), limits(MIB, u64::MAX))
            .expect_err("the byte ceiling applies to a scan");
        assert_limit(err, "uncompressed");

        let entries = gzip(&tar_of_empty_files(500));
        let err = scan_layer_owners_limited(&entries[..], tmp.path(), limits(u64::MAX, 50))
            .expect_err("the entry ceiling applies to a scan");
        assert_limit(err, "entries");
    }

    /// The flat (bundle) extraction had no ceiling at all.
    #[test]
    fn the_flat_extraction_is_bounded_too() {
        let tmp = tempfile::tempdir().unwrap();
        let bomb = gzip(&tar_with_zeros(16 * MIB));
        let err = apply_layer_flat_limited(&bomb, tmp.path(), limits(MIB, u64::MAX))
            .expect_err("the byte ceiling applies to the flat path");
        assert_limit(err, "uncompressed");
        let written = std::fs::metadata(tmp.path().join("bomb"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(written <= MIB, "{written} bytes reached the disk");

        let tmp = tempfile::tempdir().unwrap();
        let many = gzip(&tar_of_empty_files(500));
        let err = apply_layer_flat_limited(&many, tmp.path(), limits(u64::MAX, 50))
            .expect_err("the entry ceiling applies to the flat path");
        assert_limit(err, "entries");
        assert!(!tmp.path().join("f100").exists());
    }

    /// An ordinary layer is untouched by the defaults, and by a ceiling that is
    /// exactly as large as it is.
    #[test]
    fn a_normal_layer_still_unpacks() {
        let mut b = tar::Builder::new(Vec::new());
        for (path, body) in [("etc/os-release", &b"alpine"[..]), ("bin/sh", &b"#!"[..])] {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(body.len() as u64);
            b.append_data(&mut h, path, body).unwrap();
        }
        let tar = b.into_inner().unwrap();

        for (name, blob) in encodings(&tar) {
            let tmp = tempfile::tempdir().unwrap();
            extract_layer_limited(&blob[..], tmp.path(), LayerLimits::DEFAULT)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(
                std::fs::read_to_string(tmp.path().join("etc/os-release")).unwrap(),
                "alpine"
            );

            // Exactly at both ceilings is still within them.
            let tmp = tempfile::tempdir().unwrap();
            extract_layer_limited(&blob[..], tmp.path(), limits(tar.len() as u64, 2))
                .unwrap_or_else(|e| panic!("{name} at the ceiling: {e}"));
            assert!(tmp.path().join("bin/sh").exists());
        }
    }
}
