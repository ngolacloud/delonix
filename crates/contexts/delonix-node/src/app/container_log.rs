//! A container's log on disk: the live file and the one generation the log
//! shim rotates it into. Every reader goes through here, so the naming and the
//! order are written once.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The file the log shim renames the live log to when it grows past its cap.
pub fn rotated_path(live: &Path) -> PathBuf {
    let mut s = live.as_os_str().to_owned();
    s.push(".1");
    PathBuf::from(s)
}

/// Everything still on disk, oldest first, and the live file open and read to
/// its end (where a follower carries on).
///
/// BUG FIXED (2026-12-10): `logs` read only the live file. The shim rotates
/// at 1 MiB, so with 200 000 lines written 111 693 were on disk and `logs`
/// showed the 30 134 of the live file; the 81 559 in `log.1` were never shown.
///
/// A rotation can land between the two opens. The live file is opened first;
/// if `log.1` then turns out to be that same file (same inode), the rotation
/// just happened and the live handle already holds those bytes, so `log.1` is
/// skipped rather than shown twice.
pub fn read_backlog(live: &Path) -> std::io::Result<(Vec<u8>, std::fs::File)> {
    let mut live_file = std::fs::File::open(live)?;
    let live_ino = live_file.metadata()?.ino();
    let mut buf = Vec::new();
    if let Ok(mut old) = std::fs::File::open(rotated_path(live)) {
        if old.metadata().map(|m| m.ino()).ok() != Some(live_ino) {
            old.read_to_end(&mut buf)?;
        }
    }
    live_file.read_to_end(&mut buf)?;
    Ok((buf, live_file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rotated_generation_comes_first() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("log");
        std::fs::write(rotated_path(&live), "old 1\nold 2\n").unwrap();
        std::fs::write(&live, "new 1\n").unwrap();
        let (buf, _) = read_backlog(&live).unwrap();
        assert_eq!(buf, b"old 1\nold 2\nnew 1\n");
    }

    #[test]
    fn without_a_rotation_it_is_the_live_file() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("log");
        std::fs::write(&live, "only\n").unwrap();
        assert_eq!(read_backlog(&live).unwrap().0, b"only\n");
    }

    /// The rotation that lands between the two opens: `log.1` is the file
    /// already read as live, and must not be shown twice.
    #[test]
    fn a_rotation_between_the_opens_is_not_shown_twice() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("log");
        std::fs::write(&live, "same\n").unwrap();
        std::fs::hard_link(&live, rotated_path(&live)).unwrap();
        assert_eq!(read_backlog(&live).unwrap().0, b"same\n");
    }

    #[test]
    fn no_live_file_is_an_error_the_caller_reports() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("log");
        std::fs::write(rotated_path(&live), "orphan\n").unwrap();
        assert!(read_backlog(&live).is_err());
    }

    #[test]
    fn the_rotated_name_is_the_live_name_plus_dot_one() {
        assert_eq!(
            rotated_path(Path::new("/r/containers/abc/log")),
            PathBuf::from("/r/containers/abc/log.1")
        );
    }
}
