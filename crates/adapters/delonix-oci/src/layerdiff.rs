//! A build-cache layer that holds only what one step changed (ADR-0122).
//!
//! The rootless build cache used to keep, for every `COPY` and `RUN`, a full
//! copy of the stage's root filesystem, and a cache hit copied it back. On a
//! filesystem without reflinks (ext4) that is a real copy each time. Measured
//! on the `rust` template (2026-12-10): every step copied 1.24 GB, while the
//! steps changed 395 MB, 0.3 MB and 26 MB.
//!
//! Here a step is recorded as the difference it made, the way an OCI layer is:
//!
//! * an [`Index`] of the tree is taken before the step: one `lstat` per entry,
//!   0.5 s for the 16 800 entries of `rust:1.90-slim`;
//! * after the step a second walk is compared with it ([`diff`]). The paths that
//!   disappeared, or were replaced by a different file, are **whiteouts**. The
//!   paths that are new or changed go into **`layer.tar`**, with their owners,
//!   modes, times, hard links and the extended attributes an image needs
//!   (file capabilities, ACLs, `user.*`);
//! * a cache hit removes the whiteouts and unpacks the tar over the working
//!   tree ([`apply`]). Nothing that did not change is read or written.
//!
//! **What counts as changed.** An entry whose inode, type, size, mode, owner,
//! mtime or ctime differs. The ctime is the one the step cannot forge: every
//! write, `chmod`, `chown`, rename and new hard link moves it, and no syscall
//! sets it back.
//!
//! **What is not cacheable.** A step that leaves a new character or block
//! device, which a user namespace may not create, or a new FIFO, which the tar
//! crate unpacks as a regular file. Such a step is simply not saved, and the
//! next build runs it. Sockets are skipped, as image layers do.
//!
//! The walks and the unpack must see every file, including those owned by
//! subordinate ids with restrictive modes, so the CLI runs these functions in
//! the mapped user namespace, the same way it packs a build (`__buildtar`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use crate::{Error, Result};

/// The tar of new and changed entries, inside a cache entry.
pub const LAYER_FILE: &str = "layer.tar";
/// The paths a hit removes before unpacking, NUL-separated, inside a cache entry.
pub const WHITEOUTS_FILE: &str = "whiteouts";

/// What the index remembers of one entry: enough to tell that it changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub ino: u64,
    /// `st_mode`: the type and the permission bits.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime: i64,
    pub mtime_ns: i64,
    pub ctime: i64,
    pub ctime_ns: i64,
}

impl Stat {
    fn of(m: &std::fs::Metadata) -> Self {
        Self {
            ino: m.ino(),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            size: m.size(),
            mtime: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        }
    }

    /// The file type bits of `mode`.
    fn kind(&self) -> u32 {
        self.mode & 0o170000
    }
}

/// Every entry under a root, by its path relative to the root, as bytes.
///
/// A `BTreeMap` so iteration is ordered: a parent always comes before what is
/// inside it (`a` sorts before `a/b`), which is the order a tar must have.
pub type Index = BTreeMap<Vec<u8>, Stat>;

/// Walks `root` without following symbolic links and records every entry.
/// The root itself is not recorded.
pub fn index(root: &Path) -> Result<Index> {
    let mut out = Index::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in std::fs::read_dir(root.join(&rel))? {
            let e = e?;
            let r = rel.join(e.file_name());
            let m = std::fs::symlink_metadata(root.join(&r))?;
            if m.is_dir() {
                stack.push(r.clone());
            }
            out.insert(r.as_os_str().as_bytes().to_vec(), Stat::of(&m));
        }
    }
    Ok(out)
}

const INDEX_MAGIC: &[u8; 8] = b"DXIDX\0\0\x01";

/// Writes `idx` to `out`, in a binary form only this module reads.
pub fn write_index(idx: &Index, out: &Path) -> Result<()> {
    let mut w = BufWriter::new(std::fs::File::create(out)?);
    w.write_all(INDEX_MAGIC)?;
    w.write_all(&(idx.len() as u64).to_le_bytes())?;
    for (p, s) in idx {
        w.write_all(&(p.len() as u32).to_le_bytes())?;
        w.write_all(p)?;
        for v in [
            s.ino,
            u64::from(s.mode),
            u64::from(s.uid),
            u64::from(s.gid),
            s.size,
        ] {
            w.write_all(&v.to_le_bytes())?;
        }
        for v in [s.mtime, s.mtime_ns, s.ctime, s.ctime_ns] {
            w.write_all(&v.to_le_bytes())?;
        }
    }
    w.flush()?;
    Ok(())
}

/// Reads an index [`write_index`] wrote.
pub fn read_index(path: &Path) -> Result<Index> {
    let mut r = BufReader::new(std::fs::File::open(path)?);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != INDEX_MAGIC {
        return Err(Error::Layer(format!(
            "{}: not a build-cache index",
            path.display()
        )));
    }
    let mut b8 = [0u8; 8];
    let mut b4 = [0u8; 4];
    r.read_exact(&mut b8)?;
    let n = u64::from_le_bytes(b8);
    let mut out = Index::new();
    for _ in 0..n {
        r.read_exact(&mut b4)?;
        let mut p = vec![0u8; u32::from_le_bytes(b4) as usize];
        r.read_exact(&mut p)?;
        let mut u = [0u64; 5];
        for v in &mut u {
            r.read_exact(&mut b8)?;
            *v = u64::from_le_bytes(b8);
        }
        let mut i = [0i64; 4];
        for v in &mut i {
            r.read_exact(&mut b8)?;
            *v = i64::from_le_bytes(b8);
        }
        out.insert(
            p,
            Stat {
                ino: u[0],
                mode: u[1] as u32,
                uid: u[2] as u32,
                gid: u[3] as u32,
                size: u[4],
                mtime: i[0],
                mtime_ns: i[1],
                ctime: i[2],
                ctime_ns: i[3],
            },
        );
    }
    Ok(out)
}

/// What a step changed, between the index taken before it and the one after.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Diff {
    /// Removed before unpacking: paths that are gone, and paths whose entry was
    /// replaced by another (a new inode or another type). Only the topmost of a
    /// removed subtree is listed.
    pub whiteouts: Vec<Vec<u8>>,
    /// New or changed entries, parents first.
    pub entries: Vec<Vec<u8>>,
}

/// Compares two indexes of the same tree.
pub fn diff(before: &Index, after: &Index) -> Diff {
    let mut whiteouts: Vec<Vec<u8>> = before
        .iter()
        .filter(|(p, b)| match after.get(*p) {
            None => true,
            Some(a) => a.ino != b.ino || a.kind() != b.kind(),
        })
        .map(|(p, _)| p.clone())
        .collect();
    let removed: HashSet<Vec<u8>> = whiteouts.iter().cloned().collect();
    whiteouts.retain(|p| !has_ancestor_in(p, &removed));
    let entries = after
        .iter()
        .filter(|(p, a)| before.get(*p) != Some(*a))
        .map(|(p, _)| p.clone())
        .collect();
    Diff { whiteouts, entries }
}

/// Is some proper ancestor of `p` in `set`?
fn has_ancestor_in(p: &[u8], set: &HashSet<Vec<u8>>) -> bool {
    p.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .any(|(i, _)| set.contains(&p[..i]))
}

/// The extended attributes a layer keeps: file capabilities, POSIX ACLs and
/// `user.*`. Others (`security.selinux`, `trusted.*`) are either the host's
/// own labels or cannot be set from a user namespace; `cp -a`, which the cache
/// used before, also only kept them when it could.
fn kept_xattr(name: &str) -> bool {
    name == "security.capability"
        || name == "system.posix_acl_access"
        || name == "system.posix_acl_default"
        || name.starts_with("user.")
}

/// The kept extended attributes of `path`, not following a symlink.
fn xattrs(path: &Path) -> Vec<(String, Vec<u8>)> {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return Vec::new();
    };
    // SAFETY: a valid NUL-terminated path; a null buffer with size 0 asks only
    // for the length of the list.
    let len = unsafe { libc::llistxattr(c.as_ptr(), std::ptr::null_mut(), 0) };
    if len <= 0 {
        return Vec::new();
    }
    let mut names = vec![0u8; len as usize];
    // SAFETY: `names` holds `names.len()` writable bytes for the list.
    let len = unsafe { libc::llistxattr(c.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    if len <= 0 {
        return Vec::new();
    }
    names.truncate(len as usize);
    let mut out = Vec::new();
    for raw in names.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let Ok(name) = std::str::from_utf8(raw) else {
            continue;
        };
        if !kept_xattr(name) {
            continue;
        }
        let Ok(cn) = std::ffi::CString::new(raw) else {
            continue;
        };
        // SAFETY: valid NUL-terminated path and name; a null buffer with size 0
        // asks only for the value's length.
        let vlen = unsafe { libc::lgetxattr(c.as_ptr(), cn.as_ptr(), std::ptr::null_mut(), 0) };
        if vlen < 0 {
            continue;
        }
        let mut v = vec![0u8; vlen as usize];
        // SAFETY: `v` holds `v.len()` writable bytes for the value.
        let got =
            unsafe { libc::lgetxattr(c.as_ptr(), cn.as_ptr(), v.as_mut_ptr().cast(), v.len()) };
        if got < 0 {
            continue;
        }
        v.truncate(got as usize);
        out.push((name.to_string(), v));
    }
    out
}

/// Writes `entries` of `root` into `out` as a tar. `Ok(false)`, with nothing
/// written, when one of them is a device node or a FIFO (see the module docs).
pub fn write_layer(root: &Path, entries: &[Vec<u8>], out: &Path) -> Result<bool> {
    let paths: Vec<(&[u8], std::fs::Metadata)> = entries
        .iter()
        .map(|p| {
            let m = std::fs::symlink_metadata(root.join(OsStr::from_bytes(p)))?;
            Ok((p.as_slice(), m))
        })
        .collect::<Result<_>>()?;
    if paths.iter().any(|(_, m)| {
        let t = m.file_type();
        t.is_char_device() || t.is_block_device() || t.is_fifo()
    }) {
        return Ok(false);
    }
    let mut b = tar::Builder::new(BufWriter::new(std::fs::File::create(out)?));
    b.follow_symlinks(false);
    // The first path of each multiply-linked file: the next ones are written as
    // hard links to it, as `cp -a` kept them.
    let mut linked: HashMap<(u64, u64), &Path> = HashMap::new();
    for (p, m) in &paths {
        let rel = Path::new(OsStr::from_bytes(p));
        let abs = root.join(rel);
        let t = m.file_type();
        if t.is_socket() {
            continue;
        }
        let xs = xattrs(&abs);
        if !xs.is_empty() {
            let keys: Vec<String> = xs
                .iter()
                .map(|(k, _)| format!("SCHILY.xattr.{k}"))
                .collect();
            b.append_pax_extensions(
                keys.iter()
                    .map(String::as_str)
                    .zip(xs.iter().map(|(_, v)| v.as_slice())),
            )?;
        }
        let mut h = tar::Header::new_gnu();
        h.set_metadata_in_mode(m, tar::HeaderMode::Complete);
        h.set_size(0);
        if t.is_dir() {
            b.append_data(&mut h, rel, std::io::empty())?;
        } else if t.is_symlink() {
            b.append_link(&mut h, rel, std::fs::read_link(&abs)?)?;
        } else if m.nlink() > 1 && linked.contains_key(&(m.dev(), m.ino())) {
            h.set_entry_type(tar::EntryType::Link);
            b.append_link(&mut h, rel, linked[&(m.dev(), m.ino())])?;
        } else {
            if m.nlink() > 1 {
                linked.insert((m.dev(), m.ino()), rel);
            }
            h.set_size(m.size());
            b.append_data(&mut h, rel, std::fs::File::open(&abs)?)?;
        }
    }
    b.into_inner()?.flush()?;
    Ok(true)
}

/// Records what changed under `root` since the index at `before`.
///
/// Writes the new index to `index_out` (the next step's `before`), and, unless
/// the step is not cacheable, `whiteouts` and `layer.tar` into `entry_dir`.
/// Returns whether the layer was written.
pub fn snapshot(root: &Path, before: &Path, entry_dir: &Path, index_out: &Path) -> Result<bool> {
    let before = read_index(before)?;
    let after = index(root)?;
    write_index(&after, index_out)?;
    let d = diff(&before, &after);
    std::fs::create_dir_all(entry_dir)?;
    if !write_layer(root, &d.entries, &entry_dir.join(LAYER_FILE))? {
        return Ok(false);
    }
    let mut w = BufWriter::new(std::fs::File::create(entry_dir.join(WHITEOUTS_FILE))?);
    for p in &d.whiteouts {
        w.write_all(p)?;
        w.write_all(&[0])?;
    }
    w.flush()?;
    Ok(true)
}

/// Brings `root` from the state a layer was recorded against to the state
/// after it: removes the whiteouts, then unpacks `layer.tar`.
pub fn apply(root: &Path, entry_dir: &Path) -> Result<()> {
    let raw = std::fs::read(entry_dir.join(WHITEOUTS_FILE))?;
    for p in raw.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        remove_inside(root, Path::new(OsStr::from_bytes(p)))?;
    }
    let f = std::fs::File::open(entry_dir.join(LAYER_FILE))?;
    let mut a = tar::Archive::new(BufReader::new(f));
    a.set_preserve_permissions(true);
    a.set_preserve_ownerships(true);
    a.set_preserve_mtime(true);
    a.set_unpack_xattrs(true);
    a.set_overwrite(true);
    // `Archive::unpack`, except that a hard link replaces what is at its path:
    // the tar crate unlinks an old file before writing a new one, but not
    // before linking, and an unchanged tree still holds the old inode there.
    // Directories go last, deepest first, so their modes and times are set
    // after what is inside them, as `Archive::unpack` does.
    let mut dirs = Vec::new();
    for e in a.entries()? {
        let mut e = e?;
        let kind = e.header().entry_type();
        if kind == tar::EntryType::Directory {
            dirs.push(e);
            continue;
        }
        if kind == tar::EntryType::Link {
            let rel = e.path()?.into_owned();
            remove_inside(root, &rel)?;
        }
        e.unpack_in(root)?;
    }
    dirs.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut d in dirs {
        d.unpack_in(root)?;
    }
    Ok(())
}

/// Removes `root/rel` without ever going through a symbolic link: a whiteout
/// names a path, and a link planted in one of its parents must not turn that
/// into a path outside the tree. A parent that is not a directory means there
/// is nothing of the recorded tree there, and nothing is removed.
fn remove_inside(root: &Path, rel: &Path) -> Result<()> {
    let comps: Vec<Component<'_>> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for (i, c) in comps.iter().enumerate() {
        let Component::Normal(name) = c else {
            return Err(Error::Layer(format!(
                "whiteout {} leaves the root filesystem",
                rel.display()
            )));
        };
        cur.push(name);
        let m = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if i + 1 < comps.len() {
            if !m.is_dir() {
                return Ok(());
            }
            continue;
        }
        if m.is_dir() {
            std::fs::remove_dir_all(&cur)?;
        } else {
            std::fs::remove_file(&cur)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// What a tree looks like for comparing two of them: type, mode, size,
    /// content, link target and which paths share an inode.
    fn shape(root: &Path) -> BTreeMap<Vec<u8>, String> {
        let idx = index(root).unwrap();
        let mut first_of: HashMap<u64, Vec<u8>> = HashMap::new();
        idx.iter()
            .map(|(p, s)| {
                let abs = root.join(OsStr::from_bytes(p));
                let what = match s.kind() {
                    0o040000 => "dir".to_string(),
                    0o120000 => format!("link->{}", std::fs::read_link(&abs).unwrap().display()),
                    _ => {
                        let m = std::fs::symlink_metadata(&abs).unwrap();
                        let twin = if m.nlink() > 1 {
                            first_of.entry(s.ino).or_insert_with(|| p.clone()).clone()
                        } else {
                            p.clone()
                        };
                        format!(
                            "file:{}:{}",
                            String::from_utf8_lossy(&std::fs::read(&abs).unwrap()),
                            String::from_utf8_lossy(&twin)
                        )
                    }
                };
                (p.clone(), format!("{:o} {what}", s.mode & 0o7777))
            })
            .collect()
    }

    fn seed(root: &Path) {
        std::fs::create_dir_all(root.join("etc/app")).unwrap();
        std::fs::create_dir_all(root.join("var/old/deep")).unwrap();
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::write(root.join("etc/app/conf"), b"v1").unwrap();
        std::fs::write(root.join("etc/gone"), b"x").unwrap();
        std::fs::write(root.join("var/old/deep/f"), b"y").unwrap();
        std::fs::write(root.join("usr/bin/tool"), b"t").unwrap();
        std::fs::write(root.join("becomes-dir"), b"f").unwrap();
        std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();
    }

    /// Change a tree in every way a step can, record it against the index taken
    /// before, apply the layer to an untouched twin, and the twin ends up the
    /// same as the changed tree.
    #[test]
    fn a_layer_brings_a_twin_to_the_same_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let (work, twin) = (tmp.path().join("work"), tmp.path().join("twin"));
        seed(&work);
        seed(&twin);
        let before = tmp.path().join("idx");
        write_index(&index(&work).unwrap(), &before).unwrap();
        // The step.
        std::fs::write(work.join("etc/app/conf"), b"v2-longer").unwrap();
        std::fs::write(work.join("etc/new"), b"n").unwrap();
        std::fs::remove_file(work.join("etc/gone")).unwrap();
        std::fs::remove_dir_all(work.join("var/old")).unwrap();
        std::fs::set_permissions(
            work.join("usr/bin/tool"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        std::fs::hard_link(work.join("usr/bin/tool"), work.join("usr/bin/alias")).unwrap();
        std::fs::remove_file(work.join("becomes-dir")).unwrap();
        std::fs::create_dir(work.join("becomes-dir")).unwrap();
        std::fs::write(work.join("becomes-dir/inner"), b"i").unwrap();

        let entry = tmp.path().join("entry");
        let after = tmp.path().join("idx2");
        assert!(snapshot(&work, &before, &entry, &after).unwrap());
        apply(&twin, &entry).unwrap();
        assert_eq!(shape(&twin), shape(&work));
        // The new index is the changed tree's, ready for the next step.
        assert_eq!(read_index(&after).unwrap(), index(&work).unwrap());
    }

    /// The layer holds what changed, not the tree: a one-file step writes one
    /// file and the directory that holds it.
    #[test]
    fn a_small_step_makes_a_small_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        seed(&work);
        std::fs::write(work.join("usr/bin/big"), vec![7u8; 1 << 20]).unwrap();
        let before = index(&work).unwrap();
        std::fs::write(work.join("etc/app/conf2"), b"z").unwrap();
        let d = diff(&before, &index(&work).unwrap());
        assert_eq!(
            d.entries,
            vec![b"etc/app".to_vec(), b"etc/app/conf2".to_vec()]
        );
        assert!(d.whiteouts.is_empty());
    }

    /// Only the top of a removed subtree is a whiteout, and a replaced entry
    /// is one too, so the unpack never lands on the old one.
    #[test]
    fn whiteouts_name_the_top_of_what_went() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        seed(&work);
        let before = index(&work).unwrap();
        std::fs::remove_dir_all(work.join("var/old")).unwrap();
        std::fs::remove_file(work.join("becomes-dir")).unwrap();
        std::fs::create_dir(work.join("becomes-dir")).unwrap();
        let d = diff(&before, &index(&work).unwrap());
        assert_eq!(
            d.whiteouts,
            vec![b"becomes-dir".to_vec(), b"var/old".to_vec()]
        );
    }

    /// A whiteout under a parent that is now a symbolic link to outside the
    /// tree removes nothing outside it.
    #[test]
    fn a_whiteout_never_goes_through_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("etc")).unwrap();
        let entry = tmp.path().join("entry");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join(WHITEOUTS_FILE), b"etc/precious\0").unwrap();
        tar::Builder::new(std::fs::File::create(entry.join(LAYER_FILE)).unwrap())
            .into_inner()
            .unwrap();
        apply(&root, &entry).unwrap();
        assert!(
            outside.join("precious").exists(),
            "removed through the link"
        );
        assert!(remove_inside(&root, Path::new("../outside/precious")).is_err());
    }

    /// A user xattr travels with the file, where the filesystem has them.
    #[test]
    fn user_xattrs_travel_with_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (work, twin) = (tmp.path().join("work"), tmp.path().join("twin"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&twin).unwrap();
        let before = tmp.path().join("idx");
        write_index(&index(&work).unwrap(), &before).unwrap();
        let f = work.join("f");
        std::fs::write(&f, b"x").unwrap();
        let path = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path and name, and a 2-byte value.
        let rc = unsafe {
            libc::lsetxattr(
                path.as_ptr(),
                c"user.delonix".as_ptr(),
                b"ok".as_ptr().cast(),
                2,
                0,
            )
        };
        if rc != 0 {
            // This filesystem has no user xattrs: nothing to carry.
            return;
        }
        let entry = tmp.path().join("entry");
        assert!(snapshot(&work, &before, &entry, &tmp.path().join("idx2")).unwrap());
        apply(&twin, &entry).unwrap();
        assert_eq!(
            xattrs(&twin.join("f")),
            vec![("user.delonix".to_string(), b"ok".to_vec())]
        );
    }

    /// A step that leaves a new FIFO is not saved: unpacked, it would come
    /// back a regular file.
    #[test]
    fn a_new_fifo_makes_the_step_uncacheable() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        seed(&work);
        let before = tmp.path().join("idx");
        write_index(&index(&work).unwrap(), &before).unwrap();
        nix::unistd::mkfifo(
            &work.join("etc/pipe"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        let entry = tmp.path().join("entry");
        assert!(!snapshot(&work, &before, &entry, &tmp.path().join("idx2")).unwrap());
        assert!(!entry.join(WHITEOUTS_FILE).exists());
    }

    /// A written index reads back the same.
    #[test]
    fn an_index_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        seed(&work);
        let idx = index(&work).unwrap();
        let p = tmp.path().join("idx");
        write_index(&idx, &p).unwrap();
        assert_eq!(read_index(&p).unwrap(), idx);
        std::fs::write(&p, b"nonsense").unwrap();
        assert!(read_index(&p).is_err());
    }
}
