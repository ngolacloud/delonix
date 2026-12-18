//! The boot area of a `BOOT firmware` image, published as a blob of its own
//! (ADR-0126 D2, the owner's decision of 2026-12-18).
//!
//! grub is written into a disk, not into files: `grub-install` puts its boot
//! code in the MBR, its core image in the BIOS boot partition and its EFI
//! binary in the ESP, and only an appliance can run it. The build runs it once.
//! What it wrote before the root partition travels as this blob, and a pull
//! writes it back into a disk laid out the same way, with no appliance and no
//! libguestfs. What it wrote inside the root filesystem (`/boot/grub`,
//! `/etc/default/grub`, the ESP's line in `/etc/fstab`) travels as one more
//! layer.
//!
//! The area is the MBR's boot code (its first 440 bytes: the partition table
//! after them is the pulling disk's own) and every sector from the BIOS boot
//! partition to the root partition, which is the layout `DISK_SH` writes for
//! `firmware`. grub finds the root filesystem by its UUID, which the config
//! carries and the pull reuses.

use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

use delonix_model::{Error, Result};
use sha2::{Digest, Sha256};

/// The blob's media type in the manifest.
pub(crate) const MEDIA_TYPE: &str = "application/vnd.delonix.vmimage.v2.bootarea.raw+gzip";
/// Its file beside the layers (`<name>.layers/`).
pub(crate) const FILE: &str = "bootarea.raw.gz";
/// The MBR's boot code: what comes before the partition table.
pub(crate) const MBR_CODE_BYTES: u64 = 440;
/// Where `DISK_SH`'s BIOS boot partition starts.
pub(crate) const FIRST_SECTOR: u64 = 2048;
/// Where its root partition starts: the area ends there.
pub(crate) const END_SECTOR: u64 = 135_168;

const SECTOR: u64 = 512;

/// What the v2 config says of the area (`delonix.boot_area`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BootArea {
    /// `sha256:<hex>` of the gzip.
    pub(crate) digest: String,
    /// The gzip's length.
    pub(crate) size: u64,
    pub(crate) mbr_bytes: u64,
    pub(crate) first_sector: u64,
    pub(crate) end_sector: u64,
}

impl BootArea {
    /// Refused unless it is the layout this engine lays a disk out with.
    pub(crate) fn check_layout(&self) -> Result<()> {
        if (self.mbr_bytes, self.first_sector, self.end_sector)
            != (MBR_CODE_BYTES, FIRST_SECTOR, END_SECTOR)
        {
            return Err(Error::Invalid(super::po::tf(
                "the boot area is laid out as {got}, and this engine lays a disk out as {want}",
                &[
                    (
                        "got",
                        &format!(
                            "{}+{}..{}",
                            self.mbr_bytes, self.first_sector, self.end_sector
                        ),
                    ),
                    (
                        "want",
                        &format!("{MBR_CODE_BYTES}+{FIRST_SECTOR}..{END_SECTOR}"),
                    ),
                ],
            )));
        }
        Ok(())
    }
}

/// The area's length once uncompressed.
fn area_len() -> u64 {
    MBR_CODE_BYTES + (END_SECTOR - FIRST_SECTOR) * SECTOR
}

/// Reads the area out of the raw disk `raw` into a gzip at `out`, written
/// whole or not at all. The gzip carries no time and no name.
pub(crate) fn export(raw: &Path, out: &Path) -> Result<BootArea> {
    let disk = std::fs::File::open(raw)?;
    let part = out.with_extension("part");
    let written = (|| -> Result<()> {
        let f = std::fs::File::create(&part)?;
        let mut gz = flate2::GzBuilder::new()
            .mtime(0)
            .write(f, flate2::Compression::default());
        let mut mbr = vec![0u8; MBR_CODE_BYTES as usize];
        disk.read_exact_at(&mut mbr, 0)?;
        gz.write_all(&mbr)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut at = FIRST_SECTOR * SECTOR;
        let end = END_SECTOR * SECTOR;
        while at < end {
            let n = buf.len().min((end - at) as usize);
            disk.read_exact_at(&mut buf[..n], at)?;
            gz.write_all(&buf[..n])?;
            at += n as u64;
        }
        gz.finish()?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, out)?;
    let bytes = std::fs::read(out)?;
    Ok(BootArea {
        digest: format!("sha256:{:x}", Sha256::digest(&bytes)),
        size: bytes.len() as u64,
        mbr_bytes: MBR_CODE_BYTES,
        first_sector: FIRST_SECTOR,
        end_sector: END_SECTOR,
    })
}

/// Writes the area in `gz` into the raw disk `raw`, which `DISK_SH` laid out
/// for `firmware`. The partition table is the disk's own and stays. An area of
/// any other length is refused before a byte of it is written.
pub(crate) fn write(gz: &Path, raw: &Path) -> Result<()> {
    let mut area = Vec::with_capacity(area_len() as usize);
    flate2::read::GzDecoder::new(std::fs::File::open(gz)?)
        .take(area_len() + 1)
        .read_to_end(&mut area)?;
    if area.len() as u64 != area_len() {
        return Err(Error::Invalid(super::po::tf(
            "the boot area is {got} bytes, and the layout it names is {want}",
            &[
                ("got", &area.len().to_string()),
                ("want", &area_len().to_string()),
            ],
        )));
    }
    let disk = std::fs::OpenOptions::new().write(true).open(raw)?;
    let (mbr, rest) = area.split_at(MBR_CODE_BYTES as usize);
    disk.write_all_at(mbr, 0)?;
    disk.write_all_at(rest, FIRST_SECTOR * SECTOR)?;
    disk.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raw disk whose every byte says where it is, the way `DISK_SH` sizes
    /// one: the area, then some of the root partition.
    fn disk(path: &Path, seed: u8) {
        let len = (END_SECTOR + 8) * SECTOR;
        let bytes: Vec<u8> = (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn the_area_goes_back_where_it_came_from_and_nothing_else_moves() {
        let d = tempfile::tempdir().unwrap();
        let (built, pulled, gz) = (
            d.path().join("b"),
            d.path().join("p"),
            d.path().join("a.gz"),
        );
        disk(&built, 1);
        disk(&pulled, 2);
        let area = export(&built, &gz).unwrap();
        area.check_layout().unwrap();
        assert_eq!(area.size, std::fs::metadata(&gz).unwrap().len());
        write(&gz, &pulled).unwrap();
        let (b, p) = (
            std::fs::read(&built).unwrap(),
            std::fs::read(&pulled).unwrap(),
        );
        let s = SECTOR as usize;
        assert_eq!(p[..440], b[..440], "the MBR's boot code");
        assert_ne!(
            p[440..512],
            b[440..512],
            "the partition table is the pulled disk's own"
        );
        assert_ne!(
            p[512..FIRST_SECTOR as usize * s],
            b[512..FIRST_SECTOR as usize * s]
        );
        assert_eq!(
            p[FIRST_SECTOR as usize * s..END_SECTOR as usize * s],
            b[FIRST_SECTOR as usize * s..END_SECTOR as usize * s],
            "the BIOS boot partition and the ESP"
        );
        assert_ne!(
            p[END_SECTOR as usize * s..],
            b[END_SECTOR as usize * s..],
            "the root"
        );
    }

    #[test]
    fn the_same_disk_exports_the_same_blob() {
        let d = tempfile::tempdir().unwrap();
        disk(&d.path().join("b"), 3);
        let one = export(&d.path().join("b"), &d.path().join("1.gz")).unwrap();
        let two = export(&d.path().join("b"), &d.path().join("2.gz")).unwrap();
        assert_eq!(one, two);
    }

    #[test]
    fn an_area_of_another_length_is_refused_before_it_is_written() {
        let d = tempfile::tempdir().unwrap();
        let (gz, raw) = (d.path().join("a.gz"), d.path().join("r"));
        disk(&raw, 4);
        let before = std::fs::read(&raw).unwrap();
        for len in [area_len() - 1, area_len() + 1] {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(&vec![9u8; len as usize]).unwrap();
            std::fs::write(&gz, e.finish().unwrap()).unwrap();
            assert!(write(&gz, &raw).is_err(), "{len}");
            assert_eq!(std::fs::read(&raw).unwrap(), before);
        }
    }

    #[test]
    fn another_layout_is_refused() {
        let ok = BootArea {
            digest: String::new(),
            size: 0,
            mbr_bytes: MBR_CODE_BYTES,
            first_sector: FIRST_SECTOR,
            end_sector: END_SECTOR,
        };
        ok.check_layout().unwrap();
        for bad in [
            BootArea {
                mbr_bytes: 446,
                ..ok.clone()
            },
            BootArea {
                first_sector: 34,
                ..ok.clone()
            },
            BootArea {
                end_sector: 4096,
                ..ok.clone()
            },
        ] {
            assert!(bad.check_layout().is_err(), "{bad:?}");
        }
    }

    /// The constants are the layout `DISK_SH` writes for `firmware`: the BIOS
    /// boot partition at 2048, the ESP after it, the root at 135168.
    #[test]
    fn the_constants_are_the_disk_scripts_layout() {
        let s = super::super::vmfile_tree::DISK_SH;
        assert!(s.contains("first=135168"), "root start");
        assert!(s.contains("start=2048, size=2048"), "BIOS boot partition");
        assert!(s.contains("start=4096, size=131072"), "ESP");
        assert_eq!(END_SECTOR, 4096 + 131_072);
    }
}
