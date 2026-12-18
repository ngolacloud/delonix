//! OCI layers applied one over the other into ONE directory (ADR-0126 D2).
//!
//! A layered VM image is pulled as its layers, and the disk is assembled
//! locally from the tree they make together. The container store keeps each
//! layer in a directory of its own and lets overlayfs stack them. A disk needs
//! the stacked result as plain files: `mkfs.ext4 -d` reads a directory.
//!
//! What a layer says, and what happens in the tree:
//!
//! | in the layer | in the tree |
//! |---|---|
//! | a file, link, or directory | written with its owner, mode, time and extended attributes |
//! | `.wh.<name>` | `<name>` is removed, with everything under it |
//! | `<dir>/.wh..wh..opq` | what the layers BELOW left in `<dir>` is removed, and what this layer writes there stays |
//!
//! **The layer is checked against its `diff_id`** while it is applied: the
//! uncompressed tar is hashed as it streams, and a mismatch is an error. The
//! download already checked the compressed blob against the manifest; the
//! `diff_id` is what the image's config names, so this ties the tree to the
//! config the disk is assembled by.
//!
//! Owners are set as the numbers the layer records, by a process that can set
//! them: root, or root of the build's user namespace, where the subordinate
//! ids are mapped and those numbers mean the image's own users. Anyone else
//! cannot give a file away, and gets every file as their own (the tests).
//!
//! **Nothing is written outside the tree.** The tar crate confines its own
//! writes. A whiteout is this module's code, so its parent is resolved with
//! [`crate::owners::scoped_resolve`]: an earlier entry that planted a symbolic
//! link at a parent component cannot send a removal to the host.

use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::owners::{scoped_resolve, LayerLimits, LimitReader};
use crate::{Error, Result};

/// The file name that marks a directory opaque.
const OPAQUE: &str = ".wh..wh..opq";

/// Applies the gzip'd OCI layer `layer` over the tree `tree`, and refuses it
/// unless its uncompressed tar hashes to `diff_id` (`sha256:<hex>`).
///
/// A refused layer may have written part of itself: the caller throws the
/// tree away.
pub fn apply_layer(layer: &Path, tree: &Path, diff_id: &str) -> Result<()> {
    apply_layer_limited(layer, tree, diff_id, LayerLimits::from_env())
}

fn apply_layer_limited(
    layer: &Path,
    tree: &Path,
    diff_id: &str,
    limits: LayerLimits,
) -> Result<()> {
    let file = std::fs::File::open(layer).map_err(|e| err("open", layer, &e))?;
    let gz = flate2::read::GzDecoder::new(io::BufReader::with_capacity(1 << 20, file));
    let hashing = Hashing {
        inner: LimitReader::new(gz, limits.max_bytes),
        hash: Sha256::new(),
    };
    let mut archive = tar::Archive::new(hashing);
    unpack(&mut archive, tree, limits.max_entries).map_err(|e| err("apply", layer, &e))?;
    // The tar ends before its stream does (the trailing blocks of zeros), and
    // the `diff_id` covers every byte of it.
    let mut rest = archive.into_inner();
    io::copy(&mut rest, &mut io::sink()).map_err(|e| err("read", layer, &e))?;
    let got = format!("sha256:{}", hex(&rest.hash.finalize()));
    if got != diff_id {
        return Err(Error::Layer(format!(
            "{}: its content is {got}, and the image's config names {diff_id}",
            layer.display()
        )));
    }
    Ok(())
}

fn unpack<R: Read>(archive: &mut tar::Archive<R>, tree: &Path, max_entries: u64) -> io::Result<()> {
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(nix::unistd::geteuid().is_root());
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(true);
    archive.set_overwrite(true);
    // What this layer wrote, with every ancestor: an opaque marker removes what
    // the layers below left, never what this one wrote, whatever the order of
    // the entries in the tar.
    let mut written: HashSet<PathBuf> = HashSet::new();
    let mut directories = Vec::new();
    let mut count = 0u64;
    for entry in archive.entries()? {
        count += 1;
        if count > max_entries {
            return Err(crate::owners::too_many_entries(max_entries));
        }
        let mut entry = entry?;
        let raw = entry.path()?.into_owned();
        let Some(rel) = relative(&raw) else {
            // `/`, `.`, or a path that climbs: nothing a layer may write.
            if raw.components().any(|c| matches!(c, Component::ParentDir)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the entry {} climbs out of the tree", raw.display()),
                ));
            }
            continue;
        };
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let parent_rel = rel.parent().unwrap_or(Path::new("")).to_path_buf();
        if name == OPAQUE {
            if let Some(dir) = scoped_resolve(tree, &parent_rel) {
                clear_below(&dir, &parent_rel, &written)?;
            }
            continue;
        }
        if let Some(hidden) = name.strip_prefix(".wh.") {
            if let Some(dir) = scoped_resolve(tree, &parent_rel) {
                remove_any(&dir.join(hidden))?;
            }
            continue;
        }
        for a in rel.ancestors().filter(|a| !a.as_os_str().is_empty()) {
            written.insert(a.to_path_buf());
        }
        let is_dir = entry.header().entry_type().is_dir();
        // A layer may put a file where a directory was, or the other way
        // round: the tar crate overwrites a file, not a directory.
        if let Some(at) = scoped_resolve(tree, &rel) {
            if let Ok(m) = std::fs::symlink_metadata(&at) {
                if m.is_dir() != is_dir || (is_dir && m.file_type().is_symlink()) {
                    remove_any(&at)?;
                }
            }
        }
        if is_dir {
            // Last, deepest first: a directory's mode and time are set after
            // everything under it is written.
            directories.push(entry);
        } else {
            entry.unpack_in(tree)?;
        }
    }
    directories.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut d in directories {
        d.unpack_in(tree)?;
    }
    Ok(())
}

/// Removes from `dir` (at `rel` in the tree) what this layer did not write,
/// all the way down.
fn clear_below(dir: &Path, rel: &Path, written: &HashSet<PathBuf>) -> io::Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for e in entries {
        let e = e?;
        let child_rel = rel.join(e.file_name());
        let at = e.path();
        if !written.contains(&child_rel) {
            remove_any(&at)?;
        } else if e.file_type()?.is_dir() {
            clear_below(&at, &child_rel, written)?;
        }
    }
    Ok(())
}

/// Removes `p` whatever it is, without following it when it is a link.
fn remove_any(p: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The entry's path inside the tree: `None` for the tree itself and for a
/// path that names a root or climbs.
fn relative(p: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn err(what: &str, p: &Path, e: &io::Error) -> Error {
    match crate::owners::exceeded(e) {
        Some(limit) => Error::LayerLimit(format!("{what} {}: {limit}", p.display())),
        None => Error::Layer(format!("{what} {}: {e}", p.display())),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Hashes what is read through it.
struct Hashing<R> {
    inner: R,
    hash: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A gzip'd tar of `entries` at `out`, and its `diff_id`. An entry is
    /// `(path, Some(content))` for a file, `(path, None)` for a directory.
    fn layer(out: &Path, entries: &[(&str, Option<&str>)]) -> String {
        let mut tar = tar::Builder::new(Vec::new());
        for (p, content) in entries {
            let mut h = tar::Header::new_gnu();
            match content {
                Some(c) => {
                    h.set_entry_type(tar::EntryType::Regular);
                    h.set_size(c.len() as u64);
                    h.set_mode(0o644);
                    h.set_cksum();
                    tar.append_data(&mut h, p, c.as_bytes()).unwrap();
                }
                None => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_size(0);
                    h.set_mode(0o755);
                    h.set_cksum();
                    tar.append_data(&mut h, p, io::empty()).unwrap();
                }
            }
        }
        let bytes = tar.into_inner().unwrap();
        let diff_id = format!("sha256:{}", hex(&Sha256::digest(&bytes)));
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        io::Write::write_all(&mut gz, &bytes).unwrap();
        std::fs::write(out, gz.finish().unwrap()).unwrap();
        diff_id
    }

    fn files(tree: &Path) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(root: &Path, d: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(d).unwrap() {
                let e = e.unwrap();
                let rel = e.path().strip_prefix(root).unwrap().display().to_string();
                if e.file_type().unwrap().is_dir() {
                    out.push(format!("{rel}/"));
                    walk(root, &e.path(), out);
                } else {
                    out.push(rel);
                }
            }
        }
        walk(tree, tree, &mut out);
        out.sort();
        out
    }

    #[test]
    fn layers_stack_and_a_whiteout_removes_what_a_lower_one_wrote() {
        let d = tempfile::tempdir().unwrap();
        let tree = d.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let a = layer(
            &d.path().join("a"),
            &[
                ("etc", None),
                ("etc/keep", Some("1")),
                ("etc/gone", Some("2")),
                ("opt", None),
                ("opt/x/y", Some("3")),
            ],
        );
        let b = layer(
            &d.path().join("b"),
            &[
                ("etc", None),
                ("etc/.wh.gone", Some("")),
                (".wh.opt", Some("")),
                ("etc/new", Some("4")),
            ],
        );
        apply_layer(&d.path().join("a"), &tree, &a).unwrap();
        apply_layer(&d.path().join("b"), &tree, &b).unwrap();
        assert_eq!(files(&tree), ["etc/", "etc/keep", "etc/new"]);
        assert_eq!(std::fs::read_to_string(tree.join("etc/new")).unwrap(), "4");
    }

    /// The marker may come before or after what the same layer writes in the
    /// directory: either way only the lower layers' files go.
    #[test]
    fn an_opaque_marker_removes_only_what_the_layers_below_left() {
        for marker_first in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let tree = d.path().join("tree");
            std::fs::create_dir(&tree).unwrap();
            let a = layer(
                &d.path().join("a"),
                &[
                    ("d", None),
                    ("d/old", Some("1")),
                    ("d/sub", None),
                    ("d/sub/old", Some("2")),
                ],
            );
            let mut entries = vec![
                ("d", None),
                ("d/-early", Some("3")),
                ("d/sub", None),
                ("d/sub/new", Some("4")),
            ];
            let at = if marker_first { 1 } else { entries.len() };
            entries.insert(at, ("d/.wh..wh..opq", Some("")));
            let b = layer(&d.path().join("b"), &entries);
            apply_layer(&d.path().join("a"), &tree, &a).unwrap();
            apply_layer(&d.path().join("b"), &tree, &b).unwrap();
            assert_eq!(
                files(&tree),
                ["d/", "d/-early", "d/sub/", "d/sub/new"],
                "marker first: {marker_first}"
            );
        }
    }

    #[test]
    fn a_file_replaces_a_directory_and_a_directory_a_file() {
        let d = tempfile::tempdir().unwrap();
        let tree = d.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let a = layer(
            &d.path().join("a"),
            &[("x", None), ("x/in", Some("1")), ("y", Some("2"))],
        );
        let b = layer(
            &d.path().join("b"),
            &[("x", Some("3")), ("y", None), ("y/in", Some("4"))],
        );
        apply_layer(&d.path().join("a"), &tree, &a).unwrap();
        apply_layer(&d.path().join("b"), &tree, &b).unwrap();
        assert_eq!(files(&tree), ["x", "y/", "y/in"]);
    }

    #[test]
    fn a_layer_whose_content_is_not_its_diff_id_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let tree = d.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let real = layer(&d.path().join("a"), &[("f", Some("1"))]);
        let other = format!("sha256:{}", "0".repeat(64));
        assert_ne!(real, other);
        let e = apply_layer(&d.path().join("a"), &tree, &other).unwrap_err();
        assert!(e.to_string().contains(&real), "{e}");
        apply_layer(&d.path().join("a"), &tree, &real).unwrap();
    }

    /// A link planted by a lower layer does not carry a whiteout out of the
    /// tree.
    #[test]
    fn a_whiteout_under_a_planted_link_stays_in_the_tree() {
        let d = tempfile::tempdir().unwrap();
        let tree = d.path().join("tree");
        let outside = d.path().join("outside");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim"), "keep").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("link")).unwrap();
        let b = layer(&d.path().join("b"), &[("link/.wh.victim", Some(""))]);
        apply_layer(&d.path().join("b"), &tree, &b).unwrap();
        assert_eq!(
            std::fs::read_to_string(outside.join("victim")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn a_read_only_directory_still_gets_its_files_and_its_mode() {
        let d = tempfile::tempdir().unwrap();
        let tree = d.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o555);
        h.set_size(0);
        h.set_cksum();
        tar.append_data(&mut h, "ro", io::empty()).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(1);
        h.set_cksum();
        tar.append_data(&mut h, "ro/f", &b"1"[..]).unwrap();
        let bytes = tar.into_inner().unwrap();
        let diff_id = format!("sha256:{}", hex(&Sha256::digest(&bytes)));
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        io::Write::write_all(&mut gz, &bytes).unwrap();
        std::fs::write(d.path().join("l"), gz.finish().unwrap()).unwrap();
        apply_layer(&d.path().join("l"), &tree, &diff_id).unwrap();
        assert_eq!(std::fs::read_to_string(tree.join("ro/f")).unwrap(), "1");
        let mode = std::fs::metadata(tree.join("ro"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o555);
        std::fs::set_permissions(tree.join("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// What `pack_upper` writes is what this applies: the round trip keeps the
    /// files, and the `diff_id` it reports is the one this checks.
    #[test]
    fn a_packed_upper_applies_back_to_the_same_files() {
        let d = tempfile::tempdir().unwrap();
        let upper = d.path().join("upper");
        std::fs::create_dir_all(upper.join("etc/sub")).unwrap();
        std::fs::write(upper.join("etc/a"), "a").unwrap();
        std::fs::write(upper.join("etc/sub/b"), "b").unwrap();
        std::os::unix::fs::symlink("a", upper.join("etc/l")).unwrap();
        let out = d.path().join("l.tar.gz");
        let packed = crate::upper_layer::pack_upper(&upper, &out).unwrap();
        let tree = d.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        apply_layer(&out, &tree, &packed.diff_id).unwrap();
        assert_eq!(
            files(&tree),
            ["etc/", "etc/a", "etc/l", "etc/sub/", "etc/sub/b"]
        );
        assert_eq!(
            std::fs::read_link(tree.join("etc/l")).unwrap(),
            Path::new("a")
        );
    }
}
