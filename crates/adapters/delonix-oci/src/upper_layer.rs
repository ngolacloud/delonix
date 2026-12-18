//! An overlay **upper directory**, packed as an OCI layer (ADR-0126 D1).
//!
//! The rootless build keeps every step as the upper an overlay left
//! (`CACHE:overlay-v1`): the files the step wrote, plus overlayfs's own marks
//! for what it removed. An OCI layer says the same thing in another spelling,
//! and this is the translation:
//!
//! | in the upper | in the layer |
//! |---|---|
//! | a character device `0:0` at `<name>` | an empty file `.wh.<name>` |
//! | a directory with `*.overlay.opaque = y` | the directory, then `<dir>/.wh..wh..opq` |
//! | any other `*.overlay.*` attribute | nothing: it is the overlay's bookkeeping |
//! | `security.capability` and other attributes | a PAX `SCHILY.xattr.<name>` record |
//!
//! An upper that carries `*.overlay.redirect` or `*.overlay.metacopy` is
//! refused: either one means the file's content lives in a lower layer, and the
//! layer would publish a name without its bytes.
//!
//! **The same upper packs to the same bytes**, which is what lets a registry
//! and a client keep a shared layer once (D1): the entries go in name order,
//! the gzip header carries no time and no name, and nothing of the packing
//! moment (owner names, the current time) is written. A file's own time is
//! kept: it is content.
//!
//! Owners are written as the numbers this process sees. The rootless build's
//! uppers belong to subordinate ids, so the caller packs from inside the
//! build's user namespace (`__ovlrun layer`), where they read as the ids the
//! image means.

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use flate2::{Compression, GzBuilder};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// What a packed layer is, by content.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PackedLayer {
    /// `sha256:<hex>` of the gzip: the blob's digest in a manifest.
    pub digest: String,
    /// `sha256:<hex>` of the uncompressed tar: the `diff_id` in a config.
    pub diff_id: String,
    /// The gzip's length in bytes.
    pub size: u64,
}

/// The media type of what [`pack_upper`] writes.
pub const LAYER_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

/// Packs the upper directory `upper` into a gzip'd OCI layer tar at `out`.
///
/// `out` is written whole or not at all: the bytes go to a sibling first and
/// are renamed into place, so a crash never leaves a short layer under the
/// final name.
pub fn pack_upper(upper: &Path, out: &Path) -> Result<PackedLayer> {
    let part = out.with_extension("part");
    let result = pack_to(upper, &part).and_then(|packed| {
        std::fs::rename(&part, out).map_err(|e| layer_err("rename", out, e))?;
        Ok(packed)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

fn pack_to(upper: &Path, out: &Path) -> Result<PackedLayer> {
    let meta = std::fs::symlink_metadata(upper).map_err(|e| layer_err("read", upper, e))?;
    if !meta.is_dir() {
        return Err(Error::Layer(format!(
            "{} is not a directory: only an overlay upper packs as a layer",
            upper.display()
        )));
    }
    let file = std::fs::File::create(out).map_err(|e| layer_err("create", out, e))?;
    let blob = Hashing::new(io::BufWriter::new(file));
    // No time and no file name in the gzip header: two packs of one upper on
    // two days must be the same blob.
    let gz = GzBuilder::new().mtime(0).write(blob, Compression::new(6));
    let mut tar = tar::Builder::new(Hashing::new(gz));
    tar.follow_symlinks(false);
    let mut walk = Walk {
        links: HashMap::new(),
    };
    walk.dir(&mut tar, upper, Path::new(""))
        .map_err(|e| layer_err("pack", upper, e))?;
    let tar_out = tar
        .into_inner()
        .map_err(|e| layer_err("close the tar of", upper, e))?;
    let diff_id = tar_out.hex();
    let blob = tar_out
        .inner
        .finish()
        .map_err(|e| layer_err("close the gzip of", upper, e))?;
    let size = blob.len;
    let digest = blob.hex();
    let mut file = blob.inner;
    file.flush().map_err(|e| layer_err("write", out, e))?;
    file.into_inner()
        .map_err(|e| layer_err("write", out, e.into_error()))?
        .sync_all()
        .map_err(|e| layer_err("sync", out, e))?;
    Ok(PackedLayer {
        digest: format!("sha256:{digest}"),
        diff_id: format!("sha256:{diff_id}"),
        size,
    })
}

fn layer_err(what: &str, p: &Path, e: io::Error) -> Error {
    Error::Layer(format!("{what} {}: {e}", p.display()))
}

/// A writer that hashes and counts what goes through it.
struct Hashing<W> {
    inner: W,
    sha: Sha256,
    len: u64,
}

impl<W> Hashing<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            sha: Sha256::new(),
            len: 0,
        }
    }

    fn hex(&self) -> String {
        format!("{:x}", self.sha.clone().finalize())
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.sha.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The walk's memory: the first name each multiply-linked inode was written
/// under, so its other names go in as hard links to it.
struct Walk {
    links: HashMap<(u64, u64), PathBuf>,
}

/// What an entry's `*.overlay.*` attributes say about it.
#[derive(Debug, Default, PartialEq, Eq)]
struct OverlayMarks {
    opaque: bool,
}

impl Walk {
    /// Writes the children of `dir` (in the layer: `rel`), in name order.
    fn dir<W: Write>(
        &mut self,
        tar: &mut tar::Builder<W>,
        dir: &Path,
        rel: &Path,
    ) -> io::Result<()> {
        let mut names: Vec<_> = std::fs::read_dir(dir)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        for name in names {
            self.entry(tar, &dir.join(&name), &rel.join(&name), &name)?;
        }
        Ok(())
    }

    fn entry<W: Write>(
        &mut self,
        tar: &mut tar::Builder<W>,
        src: &Path,
        rel: &Path,
        name: &OsStr,
    ) -> io::Result<()> {
        let meta = std::fs::symlink_metadata(src)?;
        let ft = meta.file_type();
        if ft.is_socket() {
            // A live endpoint, not a file of the image; tar has no type for it.
            return Ok(());
        }
        if ft.is_char_device() && meta.rdev() == 0 {
            // overlayfs's whiteout: the name is deleted from the layers below.
            let mut wh = OsStr::new(".wh.").to_os_string();
            wh.push(name);
            let path = rel.parent().unwrap_or(Path::new("")).join(wh);
            let mut h = header(&meta, tar::EntryType::Regular);
            h.set_mode(0o644);
            h.set_uid(0);
            h.set_gid(0);
            return tar.append_data(&mut h, path, io::empty());
        }
        let (attrs, marks) = attributes(src)?;
        if !attrs.is_empty() {
            pax(tar, &attrs)?;
        }
        if ft.is_dir() {
            let mut h = header(&meta, tar::EntryType::Directory);
            tar.append_data(&mut h, rel, io::empty())?;
            if marks.opaque {
                let mut h = header(&meta, tar::EntryType::Regular);
                h.set_mode(0o644);
                h.set_uid(0);
                h.set_gid(0);
                tar.append_data(&mut h, rel.join(".wh..wh..opq"), io::empty())?;
            }
            return self.dir(tar, src, rel);
        }
        if ft.is_symlink() {
            let mut h = header(&meta, tar::EntryType::Symlink);
            return tar.append_link(&mut h, rel, std::fs::read_link(src)?);
        }
        if ft.is_file() {
            if meta.nlink() > 1 {
                let key = (meta.dev(), meta.ino());
                if let Some(first) = self.links.get(&key) {
                    let mut h = header(&meta, tar::EntryType::Link);
                    return tar.append_link(&mut h, rel, first);
                }
                self.links.insert(key, rel.to_path_buf());
            }
            let mut h = header(&meta, tar::EntryType::Regular);
            h.set_size(meta.len());
            return tar.append_data(&mut h, rel, std::fs::File::open(src)?);
        }
        let kind = if ft.is_fifo() {
            tar::EntryType::Fifo
        } else if ft.is_char_device() {
            tar::EntryType::Char
        } else {
            tar::EntryType::Block
        };
        let mut h = header(&meta, kind);
        if !ft.is_fifo() {
            let dev = meta.rdev();
            h.set_device_major(major(dev))?;
            h.set_device_minor(minor(dev))?;
        }
        tar.append_data(&mut h, rel, io::empty())
    }
}

/// A header with the entry's mode, owner and time, and nothing of the moment
/// it was packed (no owner names).
fn header(meta: &std::fs::Metadata, kind: tar::EntryType) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_mode(meta.mode() & 0o7777);
    h.set_uid(u64::from(meta.uid()));
    h.set_gid(u64::from(meta.gid()));
    h.set_mtime(u64::try_from(meta.mtime()).unwrap_or(0));
    h.set_size(0);
    h
}

fn major(dev: u64) -> u32 {
    (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0x0000_0fff)) as u32
}

fn minor(dev: u64) -> u32 {
    (((dev >> 12) & 0xffff_ff00) | (dev & 0x0000_00ff)) as u32
}

/// Writes a PAX extended header carrying `attrs` as `SCHILY.xattr.*` records,
/// for the entry that follows it.
fn pax<W: Write>(tar: &mut tar::Builder<W>, attrs: &[Xattr]) -> io::Result<()> {
    let mut body = Vec::new();
    for (name, value) in attrs {
        body.extend(pax_record(&format!("SCHILY.xattr.{name}"), value));
    }
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(tar::EntryType::XHeader);
    h.set_path("PaxHeaders/xattr")?;
    h.set_mode(0o644);
    h.set_size(body.len() as u64);
    h.set_mtime(0);
    h.set_cksum();
    tar.append(&h, body.as_slice())
}

/// One PAX record, `"<len> <key>=<value>\n"`, where `<len>` counts the whole
/// record including its own digits.
fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let rest = key.len() + value.len() + 3; // ' ', '=', '\n'
    let mut len = rest + 1;
    while len != rest + len.to_string().len() {
        len = rest + len.to_string().len();
    }
    let mut r = format!("{len} {key}=").into_bytes();
    r.extend_from_slice(value);
    r.push(b'\n');
    r
}

/// The attributes of `p` the layer keeps, name-sorted, and what its overlay
/// attributes say. Refuses what would make the upper not self-contained.
/// An extended attribute: its name and its value.
type Xattr = (String, Vec<u8>);

fn attributes(p: &Path) -> io::Result<(Vec<Xattr>, OverlayMarks)> {
    let mut keep = Vec::new();
    let mut marks = OverlayMarks::default();
    for name in xattr_names(p)? {
        let overlay = name
            .strip_prefix("trusted.overlay.")
            .or_else(|| name.strip_prefix("user.overlay."));
        let Some(what) = overlay else {
            if let Some(v) = xattr_get(p, &name)? {
                keep.push((name, v));
            }
            continue;
        };
        match what {
            "opaque" => {
                let v = xattr_get(p, &name)?.unwrap_or_default();
                if v == b"y" {
                    marks.opaque = true;
                } else {
                    return Err(io::Error::other(format!(
                        "{}: {name} = {:?} is an overlay mark this packer does not know",
                        p.display(),
                        String::from_utf8_lossy(&v)
                    )));
                }
            }
            "redirect" | "metacopy" => {
                return Err(io::Error::other(format!(
                    "{}: {name}: the content of this entry lives in a lower layer, so the upper cannot be published alone",
                    p.display()
                )));
            }
            // origin, impure, nlink, uuid…: the overlay's own bookkeeping.
            _ => {}
        }
    }
    keep.sort();
    Ok((keep, marks))
}

fn c_path(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::other("a path with a NUL byte"))
}

/// The names of `p`'s extended attributes, without following a symlink.
fn xattr_names(p: &Path) -> io::Result<Vec<String>> {
    let path = c_path(p)?;
    loop {
        // SAFETY: `path` is a valid C string; a null buffer of length 0 asks
        // only for the size.
        let n = unsafe { nix::libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            // A filesystem without attributes has none to keep.
            if e.raw_os_error() == Some(nix::libc::ENOTSUP) {
                return Ok(Vec::new());
            }
            return Err(e);
        }
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; n as usize];
        // SAFETY: `buf` is writable for `buf.len()` bytes.
        let m = unsafe { nix::libc::llistxattr(path.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if m < 0 {
            let e = io::Error::last_os_error();
            // The list grew between the two calls: ask again.
            if e.raw_os_error() == Some(nix::libc::ERANGE) {
                continue;
            }
            return Err(e);
        }
        buf.truncate(m as usize);
        return Ok(buf
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect());
    }
}

/// The value of attribute `name` of `p`, or `None` when it went away.
fn xattr_get(p: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let path = c_path(p)?;
    let key = CString::new(name).map_err(|_| io::Error::other("an attribute name with a NUL"))?;
    loop {
        // SAFETY: valid C strings; a null buffer of length 0 asks for the size.
        let n =
            unsafe { nix::libc::lgetxattr(path.as_ptr(), key.as_ptr(), std::ptr::null_mut(), 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(nix::libc::ENODATA) {
                return Ok(None);
            }
            return Err(e);
        }
        let mut buf = vec![0u8; n as usize];
        // SAFETY: `buf` is writable for `buf.len()` bytes.
        let m = unsafe {
            nix::libc::lgetxattr(
                path.as_ptr(),
                key.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if m < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(nix::libc::ERANGE) {
                continue;
            }
            return Err(e);
        }
        buf.truncate(m as usize);
        return Ok(Some(buf));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// One entry as read back: its path, type, size and PAX records.
    type Entry = (String, tar::EntryType, u64, Vec<Xattr>);

    fn entries(gz: &Path) -> Vec<Entry> {
        let mut a = tar::Archive::new(flate2::read::GzDecoder::new(
            std::fs::File::open(gz).unwrap(),
        ));
        a.entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let xattrs = e
                    .pax_extensions()
                    .unwrap()
                    .map(|exts| {
                        exts.map(|x| {
                            let x = x.unwrap();
                            (x.key().unwrap().to_string(), x.value_bytes().to_vec())
                        })
                        .collect()
                    })
                    .unwrap_or_default();
                let mut body = Vec::new();
                e.read_to_end(&mut body).unwrap();
                (
                    e.path().unwrap().to_string_lossy().into_owned(),
                    e.header().entry_type(),
                    e.header().size().unwrap(),
                    xattrs,
                )
            })
            .collect()
    }

    fn names(gz: &Path) -> Vec<String> {
        entries(gz).into_iter().map(|e| e.0).collect()
    }

    /// A whiteout as overlayfs writes it. Unprivileged users may make one
    /// (Linux 5.8); a host that refuses skips the test that needs it.
    fn whiteout(at: &Path) -> bool {
        use nix::sys::stat::{mknod, Mode, SFlag};
        mknod(at, SFlag::S_IFCHR, Mode::empty(), 0).is_ok()
    }

    fn set_xattr(p: &Path, name: &str, value: &[u8]) -> bool {
        let path = c_path(p).unwrap();
        let key = CString::new(name).unwrap();
        // SAFETY: valid C strings and a readable buffer of `value.len()` bytes.
        unsafe {
            nix::libc::lsetxattr(
                path.as_ptr(),
                key.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            ) == 0
        }
    }

    #[test]
    fn files_directories_and_links_go_in_name_order() {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("upper");
        std::fs::create_dir_all(up.join("etc/b")).unwrap();
        std::fs::write(up.join("etc/z.conf"), b"z").unwrap();
        std::fs::write(up.join("etc/a.conf"), b"aa").unwrap();
        std::os::unix::fs::symlink("/etc/a.conf", up.join("link")).unwrap();
        let out = t.path().join("l.tar.gz");
        let p = pack_upper(&up, &out).unwrap();
        assert_eq!(
            names(&out),
            ["etc", "etc/a.conf", "etc/b", "etc/z.conf", "link"]
        );
        let e = entries(&out);
        assert_eq!((e[1].1, e[1].2), (tar::EntryType::Regular, 2));
        assert_eq!(e[4].1, tar::EntryType::Symlink);
        assert_eq!(p.size, std::fs::metadata(&out).unwrap().len());
        assert!(p.digest.starts_with("sha256:") && p.diff_id.starts_with("sha256:"));
        assert_ne!(
            p.digest, p.diff_id,
            "the digest is of the gzip, the diff_id of the tar"
        );
        assert!(!out.with_extension("part").exists());
    }

    #[test]
    fn the_same_upper_packs_to_the_same_blob() {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("upper");
        std::fs::create_dir_all(up.join("usr/bin")).unwrap();
        for i in 0..50 {
            std::fs::write(up.join(format!("usr/bin/tool{i}")), vec![b'x'; i * 100]).unwrap();
        }
        let a = pack_upper(&up, &t.path().join("a.tgz")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let b = pack_upper(&up, &t.path().join("b.tgz")).unwrap();
        assert_eq!(a, b, "a second pack, a second later, is the same layer");
        assert_eq!(
            std::fs::read(t.path().join("a.tgz")).unwrap(),
            std::fs::read(t.path().join("b.tgz")).unwrap()
        );
    }

    #[test]
    fn a_whiteout_becomes_a_wh_file_beside_the_name_it_hides() {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("upper");
        std::fs::create_dir_all(up.join("etc/apache2")).unwrap();
        // Required, not skipped: a test that skips itself on a host that
        // refuses passes without having run.
        assert!(
            whiteout(&up.join("etc/apache2/mpm_event.load")),
            "this host refuses an unprivileged whiteout (a 0:0 character device)"
        );
        let out = t.path().join("l.tgz");
        pack_upper(&up, &out).unwrap();
        let e = entries(&out);
        let wh = e
            .iter()
            .find(|e| e.0 == "etc/apache2/.wh.mpm_event.load")
            .expect("the whiteout is in the layer under its OCI name");
        assert_eq!((wh.1, wh.2), (tar::EntryType::Regular, 0));
        assert!(
            !e.iter().any(|e| e.0 == "etc/apache2/mpm_event.load"),
            "the device itself is not in the layer"
        );
    }

    #[test]
    fn an_opaque_directory_carries_the_opq_marker_right_after_it() {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("upper");
        std::fs::create_dir_all(up.join("var/cache")).unwrap();
        std::fs::write(up.join("var/cache/new"), b"n").unwrap();
        assert!(
            set_xattr(&up.join("var/cache"), "user.overlay.opaque", b"y"),
            "this filesystem takes no user attributes"
        );
        let out = t.path().join("l.tgz");
        pack_upper(&up, &out).unwrap();
        let n = names(&out);
        let at = n.iter().position(|x| x == "var/cache").unwrap();
        assert_eq!(n[at + 1], "var/cache/.wh..wh..opq");
        assert_eq!(n[at + 2], "var/cache/new");
        let e = entries(&out);
        assert!(
            e[at].3.is_empty(),
            "the overlay's own attribute is not published: {:?}",
            e[at].3
        );
    }

    #[test]
    fn a_redirect_or_a_metacopy_is_refused() {
        for mark in ["user.overlay.redirect", "user.overlay.metacopy"] {
            let t = tempfile::tempdir().unwrap();
            let up = t.path().join("upper");
            std::fs::create_dir_all(up.join("moved")).unwrap();
            assert!(
                set_xattr(&up.join("moved"), mark, b"/old"),
                "this filesystem takes no user attributes"
            );
            let out = t.path().join("l.tgz");
            let e = pack_upper(&up, &out).unwrap_err().to_string();
            assert!(e.contains(mark) && e.contains("lower layer"), "{e}");
            assert!(!out.exists() && !out.with_extension("part").exists());
        }
    }

    #[test]
    fn other_attributes_travel_as_pax_records() {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("upper");
        std::fs::create_dir_all(&up).unwrap();
        std::fs::write(up.join("ping"), b"elf").unwrap();
        assert!(
            set_xattr(&up.join("ping"), "user.delonix.probe", b"v1"),
            "this filesystem takes no user attributes"
        );
        let out = t.path().join("l.tgz");
        pack_upper(&up, &out).unwrap();
        let e = entries(&out);
        let ping = e.iter().find(|e| e.0 == "ping").unwrap();
        assert_eq!(
            ping.3,
            [(
                "SCHILY.xattr.user.delonix.probe".to_string(),
                b"v1".to_vec()
            )]
        );
        assert_eq!(ping.2, 3, "the PAX header did not eat the file's body");
    }

    #[test]
    fn a_second_name_of_one_inode_is_a_hard_link_to_the_first() {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("upper");
        std::fs::create_dir_all(up.join("usr/bin")).unwrap();
        std::fs::write(up.join("usr/bin/gzip"), b"gzip-body").unwrap();
        std::fs::hard_link(up.join("usr/bin/gzip"), up.join("usr/bin/gunzip")).unwrap();
        let out = t.path().join("l.tgz");
        pack_upper(&up, &out).unwrap();
        let e = entries(&out);
        let gunzip = e.iter().find(|e| e.0 == "usr/bin/gunzip").unwrap();
        let gzip = e.iter().find(|e| e.0 == "usr/bin/gzip").unwrap();
        // Name order: gunzip comes first, so it carries the body.
        assert_eq!((gunzip.1, gunzip.2), (tar::EntryType::Regular, 9));
        assert_eq!((gzip.1, gzip.2), (tar::EntryType::Link, 0));
    }

    #[test]
    fn a_pax_record_counts_its_own_length() {
        // " k1234=v\n" is 9 bytes; with two digits of length, 11.
        assert_eq!(pax_record("k1234", b"v"), b"11 k1234=v\n".to_vec());
        // Crossing a digit boundary: 99 bytes besides the length, so two
        // digits (101) is wrong and three make it 102.
        let v = vec![b'a'; 95];
        let r = pax_record("k", &v);
        assert!(
            r.starts_with(b"102 "),
            "{:?}",
            String::from_utf8_lossy(&r[..4])
        );
        let len: usize = std::str::from_utf8(&r[..r.iter().position(|b| *b == b' ').unwrap()])
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(len, r.len());
    }

    #[test]
    fn something_that_is_not_a_directory_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("file");
        std::fs::write(&f, b"x").unwrap();
        let e = pack_upper(&f, &t.path().join("l.tgz")).unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");
    }
}
