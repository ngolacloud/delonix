//! An empty named volume starts with what the image has at its mount point.
//!
//! Docker and Podman copy it, and images count on that: `-v data:/etc/nginx`
//! over an empty volume used to hide the image's configuration behind an empty
//! directory, so the container came up broken and nothing said why (#1757).
//!
//! The copy is built in a directory BESIDE `_data` and moved in, never written
//! through `_data`: another container may already have the volume mounted, and
//! this runs while the host's filesystem is still visible — a symlink planted
//! halfway through a copy would lead a write out of the volume. A `rename` does
//! not follow the last component, and nobody but the engine reaches the staging
//! directory. It also means an interrupted copy leaves the volume empty.

use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

/// Beside `_data`: this volume never takes the image's content (a pod's shared
/// `emptyDir`, which Kubernetes defines as starting empty).
pub const NO_SEED_FILE: &str = ".no-seed";

/// Copies `image_dir` into the empty volume `data`, whose mount point it is.
/// `Ok(false)` when there was nothing to copy or the volume cannot be staged
/// (another filesystem is mounted on `_data`, as for a network share).
pub(crate) fn seed(image_dir: &Path, data: &Path, tag: &str) -> std::io::Result<bool> {
    let Some(parent) = data.parent() else {
        return Ok(false);
    };
    let from = std::fs::symlink_metadata(image_dir)?;
    if !from.is_dir() || std::fs::read_dir(image_dir)?.next().is_none() {
        return Ok(false);
    }
    if parent.join(NO_SEED_FILE).exists()
        || std::fs::symlink_metadata(data)?.dev() != std::fs::symlink_metadata(parent)?.dev()
    {
        return Ok(false);
    }
    let staging = parent.join(format!(".seed-{tag}"));
    let _ = std::fs::remove_dir_all(&staging);
    let moved = copy_dir(image_dir, &staging).and_then(|()| move_in(&staging, data));
    let _ = std::fs::remove_dir_all(&staging);
    moved?;
    own_and_mode(data, &from);
    Ok(true)
}

/// Moves every entry of `staging` into `data`; one another container put there
/// first is left as it is.
fn move_in(staging: &Path, data: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(staging)? {
        let e = e?;
        let to = data.join(e.file_name());
        if std::fs::symlink_metadata(&to).is_err() {
            std::fs::rename(e.path(), &to)?;
        }
    }
    Ok(())
}

/// Recursive copy with owner, mode, modification time and symlinks as they are.
/// Sockets, fifos and device nodes are not data, and are left out.
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().mode(0o700).create(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let meta = std::fs::symlink_metadata(&src)?;
        let kind = meta.file_type();
        if kind.is_dir() {
            copy_dir(&src, &dst)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)?;
            crate::lchown_one(&dst, meta.uid(), meta.gid());
        } else if kind.is_file() {
            std::fs::copy(&src, &dst)?;
            own_and_mode(&dst, &meta);
        }
    }
    own_and_mode(to, &std::fs::symlink_metadata(from)?);
    Ok(())
}

/// Owner first: a chown clears setuid/setgid. Best-effort, like every other
/// ownership step here — an id the user namespace does not map cannot be given.
fn own_and_mode(path: &Path, meta: &std::fs::Metadata) {
    crate::lchown_one(path, meta.uid(), meta.gid());
    let mode = std::fs::Permissions::from_mode(meta.mode() & 0o7777);
    let _ = std::fs::set_permissions(path, mode);
    if let (Ok(f), Ok(t)) = (std::fs::File::open(path), meta.modified()) {
        let _ = f.set_modified(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(root: &Path) -> std::path::PathBuf {
        let img = root.join("img");
        std::fs::create_dir_all(img.join("conf.d")).unwrap();
        std::fs::write(img.join("main.conf"), "a").unwrap();
        std::fs::write(img.join("conf.d/default.conf"), "b").unwrap();
        std::fs::set_permissions(img.join("main.conf"), PermissionsExt::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink("main.conf", img.join("link")).unwrap();
        img
    }

    #[test]
    fn an_empty_volume_gets_the_images_content() {
        let t = tempfile::tempdir().unwrap();
        let img = image(t.path());
        let data = t.path().join("vol/_data");
        std::fs::create_dir_all(&data).unwrap();
        assert!(seed(&img, &data, "x").unwrap());
        assert_eq!(
            std::fs::read(data.join("conf.d/default.conf")).unwrap(),
            b"b"
        );
        let mode = std::fs::metadata(data.join("main.conf")).unwrap().mode();
        assert_eq!(mode & 0o7777, 0o640);
        assert_eq!(
            std::fs::read_link(data.join("link")).unwrap(),
            Path::new("main.conf")
        );
        // Nothing is left beside the data.
        assert_eq!(std::fs::read_dir(t.path().join("vol")).unwrap().count(), 1);
    }

    #[test]
    fn a_symlink_planted_in_the_volume_is_not_written_through() {
        let t = tempfile::tempdir().unwrap();
        let img = image(t.path());
        let outside = t.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let data = t.path().join("vol/_data");
        std::fs::create_dir_all(&data).unwrap();
        std::os::unix::fs::symlink(&outside, data.join("conf.d")).unwrap();
        seed(&img, &data, "x").unwrap();
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn a_volume_marked_to_start_empty_stays_empty() {
        let t = tempfile::tempdir().unwrap();
        let img = image(t.path());
        let data = t.path().join("vol/_data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(t.path().join("vol").join(NO_SEED_FILE), "").unwrap();
        assert!(!seed(&img, &data, "x").unwrap());
        assert_eq!(std::fs::read_dir(&data).unwrap().count(), 0);
    }
}
