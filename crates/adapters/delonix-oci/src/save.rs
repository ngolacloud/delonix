//! Writing an image OUT of the store as an **OCI image layout archive** — the
//! inverse of [`crate::load::load_docker_archive`], and the local-only
//! counterpart of [`crate::registry::push_to_registry`].
//!
//! # Why this exists
//!
//! `delonix cluster load` (the equivalent of `kind load docker-image`) has to
//! hand a locally-built image to the containerd running INSIDE a `kindest/node`,
//! with no registry in between. `ctr images import` reads exactly this format,
//! so the store's blobs are re-packed as-is — nothing is re-compressed, re-hashed
//! or rebuilt, and the digests the node ends up with are byte-identical to ours.
//!
//! Not to be confused with `ImageStore::export_rootfs`/`delonix image export`,
//! which produce an OCI **runtime bundle** (an unpacked rootfs + `config.json`
//! for `runc`/`crun`) — a different artifact for a different consumer.

use crate::cas::strip;
use crate::image::{Image, ImageStore};
use crate::registry::{build_manifest, build_oci_manifest};
use crate::Result;
use std::collections::HashMap;
use std::path::Path;

/// Annotation containerd reads to NAME the imported image. Without it, `ctr
/// images import` still ingests the blobs but registers no reference, and the
/// kubelet can never resolve `image: <repo>:<tag>` — the import would look like
/// it worked and the pod would still land in `ErrImagePull`.
const CONTAINERD_IMAGE_NAME: &str = "io.containerd.image.name";
/// The standard OCI equivalent, written alongside so the archive is also
/// meaningful to readers that are not containerd (`skopeo`, `crane`, ...).
const OCI_REF_NAME: &str = "org.opencontainers.image.ref.name";

/// Writes `image` to `dest` as an OCI image layout archive, named `ref_name`
/// (a full `repo:tag`) for the importer.
///
/// The layout is the minimal legal one: `oci-layout`, `index.json`, and the
/// `blobs/sha256/<hex>` referenced by the manifest — config first, then the
/// layers in order. The manifest itself is the SAME one
/// [`crate::registry::build_manifest`] publishes to a registry, so a registry
/// pull and an archive import of the same local image produce identical content.
pub fn write_oci_archive(
    store: &ImageStore,
    image: &Image,
    ref_name: &str,
    dest: &Path,
) -> Result<()> {
    let images = [(image.clone(), ref_name.to_string())];
    write_oci_archives(store, &images, std::fs::File::create(dest)?)
}

/// [`write_oci_archive`] for several images in one archive, as `docker save A B`
/// writes them. A blob they share goes in once.
pub fn write_oci_archives<W: std::io::Write>(
    store: &ImageStore,
    images: &[(Image, String)],
    dest: W,
) -> Result<()> {
    // The media type is whatever `build_manifest` actually emitted: Docker v2
    // for an all-gzip image, OCI the moment a layer has no Docker v2s2 type. The
    // index entry MUST echo it — hard-coding Docker v2 over an OCI body was the
    // O4 incoherence on this path.
    let mut entries = Vec::new();
    for (image, ref_name) in images {
        let (manifest, digest, media_type) = build_manifest(store, image)?;
        entries.push(Entry {
            image,
            ref_name,
            media_type,
            manifest,
            digest,
        });
    }
    write_archive(store, &entries, dest)
}

/// What an archive written by [`write_oci_media_archive`] is, by digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciArchive {
    /// The image id (the config digest). The conversion does not touch the
    /// config, so this is the identity of the image whatever its manifest says.
    pub image_id: String,
    /// The digest of the manifest inside THIS archive, with OCI media types. It
    /// differs from the one a registry serves for a Docker v2 image, and names
    /// the file that was produced rather than the image.
    pub manifest_digest: String,
}

/// [`write_oci_archive`] with a manifest that carries **OCI media types**
/// (`application/vnd.oci.image.manifest.v1+json`, OCI config, OCI layers).
///
/// The config and the layers are the store's blobs, byte for byte; only the
/// manifest is rewritten. It exists for consumers that read nothing else: a
/// Proxmox VE node refuses the Docker v2 archive and accepts this one
/// (ADR-0058). `delonix image save` keeps [`write_oci_archive`], which `docker
/// load` and `ctr import` read, and nothing measured asks it to change.
///
/// A layer with no plain OCI equivalent (zstd, foreign) is refused, see
/// [`crate::registry::build_oci_manifest`].
pub fn write_oci_media_archive(
    store: &ImageStore,
    image: &Image,
    ref_name: &str,
    dest: &Path,
) -> Result<OciArchive> {
    let (manifest_bytes, manifest_digest) = build_oci_manifest(store, image)?;
    let entry = Entry {
        image,
        ref_name,
        media_type: OCI_MANIFEST_MEDIA_TYPE,
        manifest: manifest_bytes,
        digest: manifest_digest.clone(),
    };
    write_archive(store, &[entry], std::fs::File::create(dest)?)?;
    Ok(OciArchive {
        image_id: image.id.clone(),
        manifest_digest,
    })
}

const OCI_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

/// One image of an archive, with the manifest its index entry points at.
struct Entry<'a> {
    image: &'a Image,
    ref_name: &'a str,
    media_type: &'static str,
    manifest: Vec<u8>,
    digest: String,
}

/// The archive itself: the layout, the legacy `manifest.json`, and the blobs.
fn write_archive<W: std::io::Write>(store: &ImageStore, entries: &[Entry], dest: W) -> Result<()> {
    let mut tar = tar::Builder::new(dest);

    // `oci-layout` marker — an importer that does not find it treats the tar as
    // the legacy `docker save` format and looks for a `manifest.json` we do not write.
    append_file(&mut tar, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;

    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": entries.iter().map(|e| serde_json::json!({
            "mediaType": e.media_type,
            "digest": e.digest,
            "size": e.manifest.len(),
            "annotations": annotations(e.ref_name),
        })).collect::<Vec<_>>(),
    });
    append_file(&mut tar, "index.json", &serde_json::to_vec(&index)?)?;

    // Legacy `manifest.json`, exactly as `docker save` still emits alongside the
    // OCI layout. It is what makes ONE archive readable by every consumer that
    // matters here: `ctr images import` and `podman load` read the OCI layout,
    // while `docker load` and our own [`crate::load::load_docker_archive`] read
    // this. Writing only the layout would make `delonix image save` |
    // `delonix image load` fail to round-trip through our own loader.
    let legacy: Vec<_> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "Config": blob_path(&e.image.id),
                "RepoTags": [e.ref_name],
                "Layers": e.image.layers.iter().map(|d| blob_path(d)).collect::<Vec<_>>(),
            })
        })
        .collect();
    append_file(&mut tar, "manifest.json", &serde_json::to_vec(&legacy)?)?;

    // The manifest and config are a few KiB — read whole. The layers are not:
    // each is streamed straight from its blob FILE into the tar (O7), where
    // `cas().read` used to pull a multi-GB layer into a `Vec` only to re-emit it.
    let mut written = std::collections::HashSet::new();
    for e in entries {
        if written.insert(e.digest.as_str()) {
            append_blob(&mut tar, &e.digest, &e.manifest)?;
        }
        if written.insert(e.image.id.as_str()) {
            append_blob(&mut tar, &e.image.id, &store.cas().read(&e.image.id)?)?;
        }
        for digest in &e.image.layers {
            if written.insert(digest.as_str()) {
                append_blob_streaming(&mut tar, store.cas(), digest)?;
            }
        }
    }

    tar.finish()?;
    Ok(())
}

/// Appends a blob to the tar by STREAMING its file, rather than reading it into
/// memory first. The bytes written are identical to [`append_blob`]'s — same
/// path, same header (size from the file's metadata, fixed mode and mtime) — so
/// an archive of the same image stays byte-for-byte reproducible; only the peak
/// memory differs (one copy buffer instead of the whole layer).
fn append_blob_streaming<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    cas: &crate::cas::Cas,
    digest: &str,
) -> Result<()> {
    let file = std::fs::File::open(cas.path(digest))?;
    let mut header = tar::Header::new_gnu();
    header.set_size(cas.size(digest)?);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    tar.append_data(&mut header, blob_path(digest), file)?;
    Ok(())
}

/// The name annotations, as a map — PURE, so the (easy to get wrong, silent when
/// wrong) key names are covered by a test instead of only by a live import.
pub(crate) fn annotations(ref_name: &str) -> HashMap<String, String> {
    HashMap::from([
        (CONTAINERD_IMAGE_NAME.to_string(), ref_name.to_string()),
        (OCI_REF_NAME.to_string(), ref_name.to_string()),
    ])
}

/// `blobs/sha256/<hex>` for a `sha256:<hex>` digest — the layout's blob path.
pub(crate) fn blob_path(digest: &str) -> String {
    format!("blobs/sha256/{}", strip(digest))
}

fn append_blob<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    digest: &str,
    data: &[u8],
) -> Result<()> {
    append_file(tar, &blob_path(digest), data)
}

fn append_file<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    path: &str,
    data: &[u8],
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    // Fixed mtime: two archives of the SAME image are then byte-identical, which
    // keeps an import idempotent to inspect and a `sha256sum` of the artifact
    // meaningful. Nothing downstream reads it.
    header.set_mtime(0);
    header.set_cksum();
    tar.append_data(&mut header, path, data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store holding one image whose layer starts with the gzip magic (the
    /// media type is read from the first bytes; nothing decompresses it here).
    fn store_with_one_image(root: &Path) -> (ImageStore, Image, Vec<u8>, Vec<u8>) {
        let store = ImageStore::open(root).unwrap();
        let config =
            br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#
                .to_vec();
        let layer = [&[0x1f, 0x8b][..], b"not really gzip, only its magic"].concat();
        let id = store.cas().write(&config).unwrap();
        let layer_digest = store.cas().write(&layer).unwrap();
        let image = Image {
            id,
            repo_tags: vec!["img:1".into()],
            layers: vec![layer_digest],
            config: Default::default(),
            created_unix: 0,
        };
        (store, image, config, layer)
    }

    fn read_tar(path: &Path) -> HashMap<String, Vec<u8>> {
        let mut out = HashMap::new();
        let mut ar = tar::Archive::new(std::fs::File::open(path).unwrap());
        for entry in ar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
            out.insert(name, data);
        }
        out
    }

    #[test]
    fn the_oci_media_archive_rewrites_only_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, image, config, layer) = store_with_one_image(&tmp.path().join("store"));
        let dest = tmp.path().join("img.tar");

        let archive = write_oci_media_archive(&store, &image, "img:1", &dest).unwrap();
        let files = read_tar(&dest);

        let index: serde_json::Value = serde_json::from_slice(&files["index.json"]).unwrap();
        let entry = &index["manifests"][0];
        assert_eq!(
            entry["mediaType"],
            "application/vnd.oci.image.manifest.v1+json"
        );
        assert_eq!(entry["digest"], archive.manifest_digest.as_str());

        let manifest_bytes = &files[&blob_path(&archive.manifest_digest)];
        assert_eq!(
            format!("sha256:{}", crate::cas::sha256_hex(manifest_bytes)),
            archive.manifest_digest,
            "the recorded digest is the digest of the manifest in the file"
        );
        let manifest: serde_json::Value = serde_json::from_slice(manifest_bytes).unwrap();
        assert_eq!(
            manifest["mediaType"],
            "application/vnd.oci.image.manifest.v1+json"
        );
        assert_eq!(
            manifest["config"]["mediaType"],
            "application/vnd.oci.image.config.v1+json"
        );
        assert_eq!(
            manifest["layers"][0]["mediaType"],
            "application/vnd.oci.image.layer.v1.tar+gzip"
        );

        // The blobs are the store's, byte for byte, and the image id is unchanged.
        assert_eq!(archive.image_id, image.id);
        assert_eq!(files[&blob_path(&image.id)], config);
        assert_eq!(files[&blob_path(&image.layers[0])], layer);
    }

    #[test]
    fn image_save_keeps_the_docker_v2_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, image, _, _) = store_with_one_image(&tmp.path().join("store"));
        let docker = tmp.path().join("docker.tar");
        let oci = tmp.path().join("oci.tar");
        write_oci_archive(&store, &image, "img:1", &docker).unwrap();
        let archive = write_oci_media_archive(&store, &image, "img:1", &oci).unwrap();

        let files = read_tar(&docker);
        let index: serde_json::Value = serde_json::from_slice(&files["index.json"]).unwrap();
        assert_eq!(
            index["manifests"][0]["mediaType"],
            "application/vnd.docker.distribution.manifest.v2+json"
        );
        // Same image, two manifests: the digests must differ, or one of the two
        // functions is not writing what it says.
        assert_ne!(
            index["manifests"][0]["digest"],
            archive.manifest_digest.as_str()
        );
    }

    #[test]
    fn blob_path_uses_the_hex_without_the_algorithm_prefix() {
        assert_eq!(
            blob_path("sha256:abc123"),
            "blobs/sha256/abc123",
            "the layout addresses blobs by hex; leaving `sha256:` in the path \
             produces a tar containerd silently cannot resolve"
        );
        // Already-stripped input must not be mangled either.
        assert_eq!(blob_path("abc123"), "blobs/sha256/abc123");
    }

    #[test]
    fn annotations_include_the_key_that_containerd_reads() {
        let a = annotations("delonix-web:v1.2.3");
        // The containerd-specific key is the one that NAMES the image on import;
        // dropping it makes the import succeed and the pod still fail to pull.
        assert_eq!(a.get(CONTAINERD_IMAGE_NAME).unwrap(), "delonix-web:v1.2.3");
        assert_eq!(a.get(OCI_REF_NAME).unwrap(), "delonix-web:v1.2.3");
    }
}
