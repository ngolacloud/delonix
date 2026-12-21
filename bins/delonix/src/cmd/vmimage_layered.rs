//! `vm image pull` of a layered VM image (ADR-0126 D2).
//!
//! A layered image is its root filesystem's OCI layers plus a v2 config that
//! says how they become a disk. The pull:
//!
//! 1. reads the config and refuses what it cannot assemble BEFORE any layer
//!    moves: a config it does not understand, and a host without the tools
//!    the assembly runs (rc 69);
//! 2. downloads only the layers it does not have: a layer another image of
//!    this store already holds is linked from there, and announced as already
//!    there, as a container pull announces a layer it has;
//! 3. applies the layers over one tree, each checked against the `diff_id` the
//!    config names, and turns the tree into the disk with the script the build
//!    ends with;
//! 4. writes the boot area of a `BOOT firmware` image (the MBR, the BIOS
//!    boot partition and the ESP, a blob of their own) over the disk, and
//!    runs the appliance only for the rpm family's SELinux relabel, or for
//!    grub when the image carries no boot area.
//!
//! The layers stay beside the disk (`<name>.layers`), so the next image on the
//! same base downloads only its own. Pulling the digest an image already has
//! assembles nothing.

use std::path::{Path, PathBuf};

use delonix_model::{Error, Result};
use delonix_oci::registry::{ArtifactSession, PulledLayer, RemoteBlob};
use delonix_oci::upper_layer::{PackedLayer, LAYER_MEDIA_TYPE};

use super::util::state_root;
use super::vmimage::{
    self as vmi, VmImage, VmImageStore, LAYERS_CONFIG, LAYERS_INDEX, VM_IMAGE_INITRD_MEDIA_TYPE,
    VM_IMAGE_KERNEL_MEDIA_TYPE,
};
use super::vmimage_bootarea::{self as bootarea, BootArea};

/// A config is a few hundred bytes; this is a ceiling, not a budget.
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// The v2 config's `delonix` object, as the build writes it
/// (`vmfile_tree::LayeredConfig`).
#[derive(Debug, serde::Deserialize)]
struct Delonix {
    format: String,
    filesystem: String,
    size: String,
    fs_uuid: String,
    root_mode: String,
    boot: String,
    #[serde(default)]
    cmdline: Option<String>,
    family: String,
    #[serde(default)]
    device_nodes: Vec<String>,
    relabel: bool,
    #[serde(default)]
    boot_area: Option<BootArea>,
}

#[derive(Debug, serde::Deserialize)]
struct RootFs {
    diff_ids: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
struct ConfigFile {
    rootfs: RootFs,
    delonix: Delonix,
}

/// The config, checked: every value that reaches a command line or a script
/// is held to the shape the build writes.
#[derive(Debug)]
struct Config {
    diff_ids: Vec<String>,
    size: String,
    fs_uuid: String,
    root_mode: u32,
    firmware: bool,
    direct: bool,
    cmdline: Option<String>,
    device_nodes: bool,
    relabel: bool,
    boot_area: Option<BootArea>,
}

/// What a `--layered` build on this image takes from its config (ADR-0126,
/// the owner's decision of 2026-12-18: a derived image starts from the
/// published base and shares its layers), held to the shape a pull holds it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseFacts {
    pub(crate) diff_ids: Vec<String>,
    pub(crate) size: String,
    pub(crate) fs_uuid: String,
    pub(crate) firmware: bool,
    pub(crate) direct: bool,
    pub(crate) cmdline: Option<String>,
}

pub(crate) fn base_facts(config: &[u8]) -> Result<BaseFacts> {
    let c = Config::parse(config)?;
    Ok(BaseFacts {
        diff_ids: c.diff_ids,
        size: c.size,
        fs_uuid: c.fs_uuid,
        firmware: c.firmware,
        direct: c.direct,
        cmdline: c.cmdline,
    })
}

fn bad(why: &str) -> Error {
    Error::Invalid(super::po::tf(
        "this layered VM image's config is not one this engine assembles: {why}",
        &[("why", why)],
    ))
}

impl Config {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let f: ConfigFile = serde_json::from_slice(bytes).map_err(|e| bad(&e.to_string()))?;
        let d = f.delonix;
        if d.format != "vmimage.v2" {
            return Err(bad(&format!("format {}", d.format)));
        }
        if d.filesystem != "ext4" {
            return Err(bad(&format!("filesystem {}", d.filesystem)));
        }
        let digits = d.size.trim_end_matches(['K', 'M', 'G', 'T']);
        if digits.is_empty()
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || d.size.len() - digits.len() > 1
        {
            return Err(bad(&format!("size {}", d.size)));
        }
        let uuid_shape = d.fs_uuid.len() == 36
            && d.fs_uuid.char_indices().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => c == '-',
                _ => c.is_ascii_hexdigit(),
            });
        if !uuid_shape {
            return Err(bad(&format!("fs_uuid {}", d.fs_uuid)));
        }
        let root_mode = u32::from_str_radix(&d.root_mode, 8)
            .ok()
            .filter(|m| *m <= 0o7777)
            .ok_or_else(|| bad(&format!("root_mode {}", d.root_mode)))?;
        let (firmware, direct) = match d.boot.as_str() {
            "firmware" => (true, false),
            "direct" => (false, true),
            "plain" => (false, false),
            other => return Err(bad(&format!("boot {other}"))),
        };
        if !matches!(d.family.as_str(), "apt" | "dnf") {
            return Err(bad(&format!("family {}", d.family)));
        }
        // The nodes the build writes, or none: the disk script writes that
        // one list.
        let known: Vec<&str> = super::vmfile_tree::DEVICE_NODES.to_vec();
        let named: Vec<&str> = d.device_nodes.iter().map(String::as_str).collect();
        if !named.is_empty() && named != known {
            return Err(bad(&format!("device_nodes {}", named.join(","))));
        }
        // It goes into grub's configuration, written by a shell command.
        if let Some(c) = &d.cmdline {
            if !c
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" =,._:/+-@".contains(&b))
            {
                return Err(bad(&format!("cmdline {c}")));
            }
        }
        for id in &f.rootfs.diff_ids {
            let hex = id.strip_prefix("sha256:").unwrap_or("");
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad(&format!("diff_id {id}")));
            }
        }
        // The boot area belongs to a disk the firmware boots, laid out as
        // this engine lays one out.
        let boot_area = d.boot_area;
        if let Some(a) = &boot_area {
            if !firmware {
                return Err(bad(&format!("a boot area with boot {}", d.boot)));
            }
            let ahex = a.digest.strip_prefix("sha256:").unwrap_or("");
            if ahex.len() != 64 || !ahex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad(&format!("boot area {}", a.digest)));
            }
            a.check_layout()?;
        }
        Ok(Self {
            diff_ids: f.rootfs.diff_ids,
            size: d.size,
            fs_uuid: d.fs_uuid,
            root_mode,
            firmware,
            direct,
            cmdline: d.cmdline,
            device_nodes: !named.is_empty(),
            relabel: d.relabel,
            boot_area,
        })
    }

    /// What the assembly runs on this host.
    fn tools(&self) -> Vec<&'static str> {
        let mut t = vec!["qemu-img", "sfdisk", "mkfs.ext4", "debugfs"];
        if self.firmware {
            t.push("mkfs.vfat");
        }
        // grub is written by the appliance only when the image carries no
        // boot area (an image published before the boot area was).
        if (self.firmware && self.boot_area.is_none()) || self.relabel {
            t.push("virt-customize");
        }
        t
    }
}

/// The manifest's layers, split: the root filesystem's, bottom first, and the
/// kernel and initrd of a direct boot, and the boot area of a firmware boot.
struct Parts {
    tree: Vec<RemoteBlob>,
    kernel: Option<RemoteBlob>,
    initrd: Option<RemoteBlob>,
    boot_area: Option<RemoteBlob>,
}

fn parts(layers: &[RemoteBlob]) -> Result<Parts> {
    let mut p = Parts {
        tree: Vec::new(),
        kernel: None,
        initrd: None,
        boot_area: None,
    };
    for l in layers {
        let hex = l.digest.strip_prefix("sha256:").unwrap_or("");
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad(&format!("layer {}", l.digest)));
        }
        match l.media_type.as_str() {
            LAYER_MEDIA_TYPE => p.tree.push(l.clone()),
            VM_IMAGE_KERNEL_MEDIA_TYPE if p.kernel.is_none() => p.kernel = Some(l.clone()),
            VM_IMAGE_INITRD_MEDIA_TYPE if p.initrd.is_none() => p.initrd = Some(l.clone()),
            bootarea::MEDIA_TYPE if p.boot_area.is_none() => p.boot_area = Some(l.clone()),
            other => return Err(bad(&format!("layer media type {other}"))),
        }
    }
    Ok(p)
}

/// The boot area the config describes is the blob the manifest carries: the
/// config is what the disk is checked against, the blob is what is written.
fn same_boot_area(cfg: &Config, p: &Parts) -> Result<()> {
    match (&cfg.boot_area, &p.boot_area) {
        (None, None) => Ok(()),
        (Some(a), Some(b)) if a.digest == b.digest && a.size == b.size => Ok(()),
        (Some(a), Some(b)) => Err(bad(&format!(
            "boot area {} in the config, {} in the manifest",
            a.digest, b.digest
        ))),
        (Some(a), None) => Err(bad(&format!("boot area {} not in the manifest", a.digest))),
        (None, Some(b)) => Err(bad(&format!("boot area {} not in the config", b.digest))),
    }
}

fn hex(digest: &str) -> &str {
    digest.trim_start_matches("sha256:")
}

/// A layer this store already holds under another image's layers, by name and
/// size; the download checks its digest before it counts as there.
fn held_elsewhere(store: &VmImageStore, b: &RemoteBlob, not_in: &Path) -> Option<PathBuf> {
    let want = format!("{}.tar.gz", hex(&b.digest));
    std::fs::read_dir(store.dir())
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|d| d.extension().is_some_and(|x| x == "layers") && d != not_in)
        .map(|d| d.join(&want))
        .find(|f| std::fs::metadata(f).is_ok_and(|m| m.len() == b.size))
}

/// A kernel or initrd another direct-boot image of this store already has
/// (`<name>.vmlinuz`, `<name>.initrd`), by size: two images on one base
/// usually boot the same kernel. The download checks its digest, so a file of
/// the same size and other bytes is fetched after all.
fn boot_file_elsewhere(store: &VmImageStore, b: &RemoteBlob, ext: &str) -> Option<PathBuf> {
    std::fs::read_dir(store.dir())
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|f| f.extension().is_some_and(|x| x == ext))
        .find(|f| std::fs::metadata(f).is_ok_and(|m| m.is_file() && m.len() == b.size))
}

/// `file` has `b`'s size: worth handing to the download, which checks the
/// digest.
fn blob_is_at(file: &Path, b: &RemoteBlob) -> bool {
    std::fs::metadata(file).is_ok_and(|m| m.len() == b.size)
}

/// `dst` from `src`, linked when they share a filesystem.
fn link_or_copy(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::hard_link(src, dst).is_err() {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

/// What a layered pull did, for the caller to say: `vm image pull` prints it,
/// a build pulling its base does not write the build's stdout.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pulled {
    Assembled,
    /// The store already had this digest: nothing fetched, nothing made.
    Already,
}

pub(crate) fn pull(
    store: &VmImageStore,
    mut s: ArtifactSession,
    source: &str,
    name: &str,
    verify: Option<&Path>,
) -> Result<Pulled> {
    // The digest this image already is: nothing to fetch, not even the
    // config.
    let disk = store.qcow2_path(name);
    let layers_dir = store.layers_dir(name);
    if store.get(name).is_ok_and(|i| i.digest == s.manifest_digest)
        && disk.exists()
        && layers_dir.join(LAYERS_INDEX).exists()
    {
        verify_signature(&s, source, verify)?;
        return Ok(Pulled::Already);
    }
    vmi::refuse_replacing_in_use(&state_root(), &disk, name)?;
    let config_blob = s.config.clone();
    let config_bytes = s.small_blob(&config_blob, MAX_CONFIG_BYTES)?;
    let cfg = Config::parse(&config_bytes)?;
    let p = parts(&s.layers)?;
    if p.tree.len() != cfg.diff_ids.len() {
        return Err(bad(&format!(
            "{} layers and {} diff_ids",
            p.tree.len(),
            cfg.diff_ids.len()
        )));
    }
    if cfg.direct != p.kernel.is_some() {
        return Err(bad(&format!(
            "boot {} with{} a kernel layer",
            if cfg.direct {
                "direct"
            } else {
                "from the disk"
            },
            if p.kernel.is_some() { "" } else { "out" }
        )));
    }
    same_boot_area(&cfg, &p)?;
    // Nothing moves before the host is known to finish what it starts.
    vmi::refuse_missing_tools_for(&cfg.tools(), vmi::Needs::Pull)?;
    if delonix_linux::is_rootless() && !delonix_linux::can_map_id_range() {
        return Err(Error::Invalid(
            super::po::t(
                "a layered VM image is assembled in a user namespace, and this user has no subordinate id range: add one to /etc/subuid and /etc/subgid (`usermod --add-subuids 100000-165535 --add-subgids 100000-165535 $USER`)",
            )
            .to_string(),
        ));
    }
    // The layers, into a directory of their own until the disk is made: an
    // interrupted pull resumes from it.
    let staging = PathBuf::from(format!("{}.pull", layers_dir.display()));
    std::fs::create_dir_all(&staging)?;
    let mut wanted: Vec<(RemoteBlob, PathBuf)> = Vec::new();
    for b in &p.tree {
        let f = staging.join(format!("{}.tar.gz", hex(&b.digest)));
        if !f.exists() {
            if let Some(src) = held_elsewhere(store, b, &staging) {
                link_or_copy(&src, &f)?;
            }
        }
        wanted.push((b.clone(), f));
    }
    let kernel_file = staging.join("vmlinuz");
    let initrd_file = staging.join("initrd");
    for (blob, file, ext) in [
        (&p.kernel, &kernel_file, "vmlinuz"),
        (&p.initrd, &initrd_file, "initrd"),
    ] {
        let Some(b) = blob else { continue };
        if !blob_is_at(file, b) {
            let _ = std::fs::remove_file(file);
            if let Some(src) = boot_file_elsewhere(store, b, ext) {
                link_or_copy(&src, file)?;
            }
        }
        wanted.push((b.clone(), file.clone()));
    }
    let area_file = staging.join(bootarea::FILE);
    if let Some(b) = &p.boot_area {
        wanted.push((b.clone(), area_file.clone()));
    }
    let renderer = super::output::PullRenderer::new();
    let on_event = |ev: delonix_oci::registry::PullEvent<'_>| renderer.handle(ev);
    let refs: Vec<(&RemoteBlob, &Path)> = wanted.iter().map(|(b, f)| (b, f.as_path())).collect();
    match s.pull_to_files(&refs, Some(&on_event)) {
        Ok(_) => renderer.finish(),
        Err(e) => {
            renderer.abort();
            return Err(e.into());
        }
    }
    verify_signature(&s, source, verify)?;
    let extras: Vec<Option<PulledLayer>> = [&p.kernel, &p.initrd]
        .iter()
        .map(|l| {
            l.as_ref().map(|l| PulledLayer {
                digest: l.digest.clone(),
                size: l.size,
            })
        })
        .collect();
    let boot = vmi::pulled_boot(&s.annotations, &extras)?;
    if cfg.direct && boot.is_none() {
        return Err(bad("boot direct, and no boot annotations"));
    }

    let work = store
        .dir()
        .join(format!(".assemble-{}", delonix_node::generate_id()));
    let area = p.boot_area.as_ref().map(|_| area_file.as_path());
    let assembled = assemble(&cfg, &wanted[..p.tree.len()], area, &work, &disk);
    remove_tree(&work);
    assembled?;

    // The disk is in place: the boot files and the layers follow it.
    match &boot {
        Some(b) => {
            std::fs::rename(&kernel_file, store.kernel_path(name))?;
            if b.initrd_sha256.is_some() {
                std::fs::rename(&initrd_file, store.initrd_path(name))?;
            } else {
                let _ = std::fs::remove_file(store.initrd_path(name));
            }
        }
        None => {
            let _ = std::fs::remove_file(store.kernel_path(name));
            let _ = std::fs::remove_file(store.initrd_path(name));
        }
    }
    let index: Vec<PackedLayer> = p
        .tree
        .iter()
        .zip(&cfg.diff_ids)
        .map(|(b, d)| PackedLayer {
            digest: b.digest.clone(),
            diff_id: d.clone(),
            size: b.size,
        })
        .collect();
    std::fs::write(
        staging.join(LAYERS_INDEX),
        serde_json::to_vec_pretty(&index).map_err(|e| Error::Invalid(e.to_string()))?,
    )?;
    std::fs::write(staging.join(LAYERS_CONFIG), &config_bytes)?;
    if layers_dir.exists() {
        std::fs::remove_dir_all(&layers_dir)?;
    }
    std::fs::rename(&staging, &layers_dir)?;

    let size = std::fs::metadata(&disk).map(|m| m.len()).unwrap_or(0);
    let img = VmImage::pulled(name, source, &s.manifest_digest, size);
    let mut img = vmi::apply_pulled_annotations(img, &s.annotations);
    img.boot = boot;
    store.save(&img)?;
    Ok(Pulled::Assembled)
}

/// The tree from the layers, then the disk from the tree, into `disk` through
/// a sibling: a failed assembly leaves no disk under the image's name.
fn assemble(
    cfg: &Config,
    layers: &[(RemoteBlob, PathBuf)],
    boot_area: Option<&Path>,
    work: &Path,
    disk: &Path,
) -> Result<()> {
    let tree = work.join("tree");
    std::fs::create_dir_all(&tree)?;
    let mut prog = super::output::Progress::new();
    prog.step(
        &super::po::tf("applying {n} layers", &[("n", &layers.len().to_string())]),
        "🧱",
    );
    let pairs: Vec<(PathBuf, String)> = layers
        .iter()
        .zip(&cfg.diff_ids)
        .map(|((_, f), d)| (f.clone(), d.clone()))
        .collect();
    if let Err(e) = super::vmfile_tree::apply_layers(&tree, &pairs) {
        prog.fail();
        return Err(e);
    }
    prog.ok();
    let part = PathBuf::from(format!("{}.assembling", disk.display()));
    let made = super::vmfile_tree::pulled_tree_to_disk(
        &super::vmfile_tree::PulledTree {
            tree: &tree,
            work,
            disk: &part,
            size: &cfg.size,
            fs_uuid: &cfg.fs_uuid,
            root_mode: cfg.root_mode,
            firmware: cfg.firmware,
            cmdline: cfg.cmdline.as_deref(),
            device_nodes: cfg.device_nodes,
            relabel: cfg.relabel,
            boot_area,
        },
        &mut prog,
    );
    if let Err(e) = made {
        prog.fail();
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, disk)?;
    Ok(())
}

/// `--verify`, pinned to the manifest this pull read (see `cmd_pull`).
fn verify_signature(s: &ArtifactSession, source: &str, verify: Option<&Path>) -> Result<()> {
    let Some(key) = verify else {
        return Ok(());
    };
    let pem = super::util::read_verify_key("--verify", key)?;
    let digest =
        delonix_oci::verify_pulled_signature_at(&state_root(), source, &s.manifest_digest, &pem)?;
    println!(
        "{}",
        super::po::tf(
            "valid signature for {reference} ({digest})",
            &[("reference", source), ("digest", &digest)],
        )
    );
    Ok(())
}

/// The tree's files belong to subordinate ids when rootless.
fn remove_tree(p: &Path) {
    if p.exists() && std::fs::remove_dir_all(p).is_err() {
        delonix_linux::remove_tree_mapped(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(delonix: serde_json::Value) -> Vec<u8> {
        let mut d = serde_json::json!({
            "format": "vmimage.v2",
            "filesystem": "ext4",
            "size": "4G",
            "fs_uuid": "0f0e0d0c-0b0a-4900-8000-000000000001",
            "root_mode": "755",
            "boot": "direct",
            "cmdline": null,
            "family": "apt",
            "device_nodes": super::super::vmfile_tree::DEVICE_NODES,
            "relabel": false,
        });
        for (k, v) in delonix.as_object().unwrap() {
            d[k] = v.clone();
        }
        serde_json::to_vec(&serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", "a".repeat(64))]},
            "delonix": d,
        }))
        .unwrap()
    }

    #[test]
    fn the_config_the_build_writes_is_read_back() {
        let c = Config::parse(&config(serde_json::json!({}))).unwrap();
        assert_eq!(c.size, "4G");
        assert_eq!(c.root_mode, 0o755);
        assert!(c.direct && !c.firmware && c.device_nodes && !c.relabel);
        assert_eq!(c.tools(), ["qemu-img", "sfdisk", "mkfs.ext4", "debugfs"]);
    }

    /// What needs an appliance asks for libguestfs before anything moves;
    /// what does not, does not.
    #[test]
    fn libguestfs_is_asked_for_only_by_grub_and_the_relabel() {
        let fw = Config::parse(&config(serde_json::json!({"boot": "firmware"}))).unwrap();
        assert!(fw.tools().contains(&"virt-customize") && fw.tools().contains(&"mkfs.vfat"));
        let rpm = Config::parse(&config(
            serde_json::json!({"family": "dnf", "relabel": true, "device_nodes": []}),
        ))
        .unwrap();
        assert!(rpm.tools().contains(&"virt-customize"));
        assert!(!rpm.device_nodes);
    }

    /// Every value that reaches a command line or a script is held to the
    /// shape the build writes.
    #[test]
    fn a_config_out_of_shape_is_refused() {
        for (k, v) in [
            ("format", serde_json::json!("vmimage.v3")),
            ("filesystem", serde_json::json!("xfs")),
            ("size", serde_json::json!("4G; reboot")),
            ("size", serde_json::json!("G")),
            ("size", serde_json::json!("4GG")),
            ("fs_uuid", serde_json::json!("not-a-uuid")),
            ("root_mode", serde_json::json!("17777")),
            ("boot", serde_json::json!("pxe")),
            ("family", serde_json::json!("pacman")),
            ("device_nodes", serde_json::json!(["sda:8:0"])),
            ("cmdline", serde_json::json!("quiet'; rm -rf /; '")),
        ] {
            let e = Config::parse(&config(serde_json::json!({ k: v }))).unwrap_err();
            assert!(e.to_string().contains(k), "{k}: {e}");
        }
        let mut bad_id: serde_json::Value =
            serde_json::from_slice(&config(serde_json::json!({}))).unwrap();
        bad_id["rootfs"]["diff_ids"][0] = serde_json::json!("sha256:../../etc");
        assert!(Config::parse(&serde_json::to_vec(&bad_id).unwrap()).is_err());
    }

    #[test]
    fn the_manifest_layers_split_into_the_tree_and_the_boot_files() {
        let blob = |m: &str, c: char| RemoteBlob {
            media_type: m.into(),
            digest: format!("sha256:{}", c.to_string().repeat(64)),
            size: 1,
        };
        let p = parts(&[
            blob(LAYER_MEDIA_TYPE, 'a'),
            blob(LAYER_MEDIA_TYPE, 'b'),
            blob(VM_IMAGE_KERNEL_MEDIA_TYPE, 'c'),
            blob(VM_IMAGE_INITRD_MEDIA_TYPE, 'd'),
        ])
        .unwrap();
        assert_eq!(p.tree.len(), 2);
        assert!(p.kernel.is_some() && p.initrd.is_some());
        assert!(parts(&[blob("application/vnd.delonix.vmimage.v1.qcow2", 'a')]).is_err());
    }

    fn area(c: char) -> serde_json::Value {
        serde_json::json!({
            "digest": format!("sha256:{}", c.to_string().repeat(64)),
            "size": 7,
            "mbr_bytes": bootarea::MBR_CODE_BYTES,
            "first_sector": bootarea::FIRST_SECTOR,
            "end_sector": bootarea::END_SECTOR,
        })
    }

    /// A firmware image with its boot area asks the host for no appliance:
    /// grub came in the blob (ADR-0126, the owner's decision of 2026-12-18).
    #[test]
    fn a_firmware_image_with_its_boot_area_needs_no_libguestfs() {
        let fw = Config::parse(&config(
            serde_json::json!({"boot": "firmware", "boot_area": area('e')}),
        ))
        .unwrap();
        assert!(!fw.tools().contains(&"virt-customize"), "{:?}", fw.tools());
        assert!(fw.tools().contains(&"mkfs.vfat"));
        // The relabel still needs it.
        let rpm = Config::parse(&config(serde_json::json!({
            "boot": "firmware", "boot_area": area('e'),
            "family": "dnf", "relabel": true, "device_nodes": [],
        })))
        .unwrap();
        assert!(rpm.tools().contains(&"virt-customize"));
    }

    #[test]
    fn a_boot_area_out_of_place_or_shape_is_refused() {
        let e = Config::parse(&config(serde_json::json!({"boot_area": area('e')}))).unwrap_err();
        assert!(e.to_string().contains("boot area"), "{e}");
        let mut a = area('e');
        a["digest"] = serde_json::json!("sha256:../../x");
        let e = Config::parse(&config(
            serde_json::json!({"boot": "firmware", "boot_area": a}),
        ))
        .unwrap_err();
        assert!(e.to_string().contains("../../x"), "{e}");
        let mut a = area('e');
        a["end_sector"] = serde_json::json!(4096);
        let e = Config::parse(&config(
            serde_json::json!({"boot": "firmware", "boot_area": a}),
        ))
        .unwrap_err();
        assert!(e.to_string().contains("4096"), "{e}");
    }

    /// The config's boot area and the manifest's are the same blob, or the
    /// pull stops before anything moves.
    #[test]
    fn the_boot_area_of_the_config_is_the_manifests() {
        let blob = |m: &str, c: char, size: u64| RemoteBlob {
            media_type: m.into(),
            digest: format!("sha256:{}", c.to_string().repeat(64)),
            size,
        };
        let cfg = Config::parse(&config(
            serde_json::json!({"boot": "firmware", "boot_area": area('e')}),
        ))
        .unwrap();
        let with = |c: char, size: u64| {
            parts(&[
                blob(LAYER_MEDIA_TYPE, 'a', 1),
                blob(bootarea::MEDIA_TYPE, c, size),
            ])
            .unwrap()
        };
        assert!(same_boot_area(&cfg, &with('e', 7)).is_ok());
        assert!(same_boot_area(&cfg, &with('f', 7)).is_err());
        assert!(same_boot_area(&cfg, &with('e', 8)).is_err());
        assert!(same_boot_area(&cfg, &parts(&[blob(LAYER_MEDIA_TYPE, 'a', 1)]).unwrap()).is_err());
        let plain = Config::parse(&config(serde_json::json!({"boot": "firmware"}))).unwrap();
        assert!(same_boot_area(&plain, &with('e', 7)).is_err());
        // Two boot areas are not one.
        assert!(parts(&[
            blob(bootarea::MEDIA_TYPE, 'e', 7),
            blob(bootarea::MEDIA_TYPE, 'f', 7)
        ])
        .is_err());
    }

    /// The kernel of another image of the store is offered by its size; the
    /// download decides by the digest.
    #[test]
    fn a_kernel_another_image_boots_is_offered_by_its_size() {
        let d = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(d.path()).unwrap();
        let k = RemoteBlob {
            media_type: VM_IMAGE_KERNEL_MEDIA_TYPE.into(),
            digest: format!("sha256:{}", "f".repeat(64)),
            size: 4,
        };
        assert_eq!(boot_file_elsewhere(&store, &k, "vmlinuz"), None);
        std::fs::write(store.kernel_path("a:1"), b"kern").unwrap();
        std::fs::write(store.initrd_path("a:1"), b"init").unwrap();
        assert_eq!(
            boot_file_elsewhere(&store, &k, "vmlinuz"),
            Some(store.kernel_path("a:1"))
        );
        assert_eq!(
            boot_file_elsewhere(&store, &k, "initrd"),
            Some(store.initrd_path("a:1"))
        );
        let other = RemoteBlob { size: 5, ..k };
        assert_eq!(boot_file_elsewhere(&store, &other, "vmlinuz"), None);
    }

    /// A layer another image of the store holds is found by its name and
    /// size, and never in the directory being filled.
    #[test]
    fn a_layer_held_by_another_image_is_found_there() {
        let d = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(d.path()).unwrap();
        let b = RemoteBlob {
            media_type: LAYER_MEDIA_TYPE.into(),
            digest: format!("sha256:{}", "e".repeat(64)),
            size: 3,
        };
        let other = store.layers_dir("other:1");
        std::fs::create_dir_all(&other).unwrap();
        let staging = PathBuf::from(format!("{}.pull", store.layers_dir("me:1").display()));
        assert_eq!(held_elsewhere(&store, &b, &staging), None);
        std::fs::write(other.join(format!("{}.tar.gz", "e".repeat(64))), b"abc").unwrap();
        assert_eq!(
            held_elsewhere(&store, &b, &staging),
            Some(other.join(format!("{}.tar.gz", "e".repeat(64))))
        );
        let short = RemoteBlob {
            size: 4,
            ..b.clone()
        };
        assert_eq!(
            held_elsewhere(&store, &short, &staging),
            None,
            "another size is another blob"
        );
        assert_eq!(
            held_elsewhere(&store, &b, &other),
            None,
            "not the directory being filled"
        );
    }
}
