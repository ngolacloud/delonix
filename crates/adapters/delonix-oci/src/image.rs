//! The model of an image and its local store.

use crate::cas::{strip, Cas};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// The subset of the OCI config that Delonix uses (Cmd/Env) + Delonix extensions
/// (resource limits embedded in the image — something Docker does not have).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ImageConfig {
    /// The default command (Docker: `Cmd`).
    #[serde(default)]
    pub cmd: Vec<String>,
    /// The entry executable (Docker: `Entrypoint`). Many images set only
    /// this (without `Cmd`); the final command is `entrypoint + cmd` (or `entrypoint +
    /// user args`).
    #[serde(default)]
    pub entrypoint: Vec<String>,
    /// The default environment variables (Docker: `Env`).
    #[serde(default)]
    pub env: Vec<String>,
    /// Embedded CPU limit (`CPUS` in the Delonix Dockerfile), e.g. "0.5".
    #[serde(default)]
    pub cpus: Option<String>,
    /// Embedded memory limit (`MEMORY`), e.g. "96M".
    #[serde(default)]
    pub memory: Option<String>,
    /// Embedded security posture (`SECURITY`): e.g. `["userns","apparmor"]`.
    #[serde(default)]
    pub security: Vec<String>,
    /// The image's `HEALTHCHECK` as the OCI `Test` array, PRESERVING its form
    /// (review 2026-11-04): `["CMD", prog, args…]` (exec — runs with NO shell, the
    /// distroless case), `["CMD-SHELL", script]` (needs `/bin/sh`), or `["NONE"]`.
    /// Was `Option<String>`, which flattened every probe to a shell command and
    /// dropped the exec form — the distroless blocker. A record that stored the old
    /// bare string deserializes as `None` here (type changed), and the next
    /// pull/build repopulates it.
    #[serde(default)]
    pub healthcheck: Option<Vec<String>>,
    /// Ports the image declares it EXPOSEs (OCI `ExposedPorts`), each as
    /// `port` or `port/proto` (`tcp` when no proto). `docker run -P`/
    /// `--publish-all` publishes one host port per entry. Empty = none.
    #[serde(default)]
    pub exposed_ports: Vec<String>,
    /// The default user (Docker/OCI: `User`), e.g. `"elasticsearch"`,
    /// `"1000"` or `"1000:1000"`. Empty = root (uid 0). Images such as
    /// Elasticsearch refuse to run as root, so the runtime switches to this
    /// uid/gid before the `exec` (in rootless, via the `newuidmap` subuid map).
    #[serde(default)]
    pub user: String,
    /// Default working directory (Docker/OCI: `WorkingDir`), e.g. `"/data"`,
    /// `"/app"`. Empty = `/`. The runtime `chdir`s here before the `exec` — without
    /// this, entrypoints that operate on the CWD (e.g. redis/postgres's `chown -R`) run
    /// from `/` and touch `/sys` (RO). [[delonix-rootless-user]]
    #[serde(default)]
    pub working_dir: String,
    /// OCI architecture (`amd64`, `arm64`, ...) this image was built/pulled
    /// for. `#[serde(default)]` to `host_arch_default()` so images persisted
    /// before this field existed (always host-arch, since cross-arch wasn't
    /// possible then) still deserialize correctly. Lets a `--platform`-aware
    /// resolver (`resolve_or_pull_platform`) tell a locally-tagged image apart
    /// from one that just happens to share the same tag under a different
    /// arch — a plain tag lookup alone can't make that distinction.
    #[serde(default = "host_arch_default")]
    pub architecture: String,
}

/// OCI architecture of the HOST — the default `ImageConfig::architecture`
/// takes for images that predate the field, and for anything built/pulled
/// without an explicit `--platform`. Same mapping as `build::oci_arch`/
/// `registry::target_arch` (kept private in each of those; duplicated here
/// rather than exposed cross-module for a 3-line mapping table).
pub fn host_arch_default() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "arm",
        other => other,
    }
    .to_string()
}

/// The `HEALTHCHECK` `Test` array out of a raw OCI/Docker config blob, form
/// preserved (`["CMD", …]`/`["CMD-SHELL", …]`/`["NONE"]`). `Healthcheck` is a
/// Docker extension the `oci_spec` `Config` type does not model, so it is dug
/// out of the JSON by hand — the same way the loaders read `architecture`.
/// `None` when the image declares no healthcheck (or an empty `Test`).
pub(crate) fn healthcheck_test(config_bytes: &[u8]) -> Option<Vec<String>> {
    serde_json::from_slice::<serde_json::Value>(config_bytes)
        .ok()
        .and_then(|v| {
            v.get("config")
                .and_then(|c| c.get("Healthcheck"))
                .and_then(|h| h.get("Test"))
                .and_then(|t| t.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect::<Vec<_>>()
                })
        })
        .filter(|t: &Vec<String>| !t.is_empty())
}

pub use delonix_compute::image_ref::{check_reference, Built, Declared};

/// A locally registered image.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Image {
    /// Image id = digest of the config blob (`sha256:...`).
    pub id: String,
    /// The tags (`name:tag`) that point to this image.
    pub repo_tags: Vec<String>,
    /// Digests of the *layers*, from base to top.
    pub layers: Vec<String>,
    /// The resolved config (Cmd/Env).
    pub config: ImageConfig,
    /// Import/build instant (Unix seconds).
    pub created_unix: u64,
}

impl Image {
    /// The first 12 characters of the id (hex).
    pub fn short_id(&self) -> String {
        strip(&self.id).chars().take(12).collect()
    }

    /// The `scratch` pseudo-image (Docker): an EMPTY base, with no layers or config.
    /// It does NOT resolve in the store nor pull from a registry — it is the empty
    /// starting point for `FROM scratch`. `export_rootfs` over it produces an empty rootfs.
    pub fn scratch() -> Self {
        Image {
            id: "sha256:scratch".into(), // sentinel; there is no real config blob
            repo_tags: vec!["scratch:latest".into()],
            layers: Vec::new(),
            config: ImageConfig::default(),
            created_unix: 0,
        }
    }
}

/// The image store: JSON records + blobs in the CAS.
pub struct ImageStore {
    root: PathBuf,
    cas: Cas,
}

impl ImageStore {
    /// Opens (creating) the store. `$DELONIX_ROOT` or `/var/lib/delonix`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("images"))?;
        fs::create_dir_all(root.join("layers"))?;
        fs::create_dir_all(root.join("containers"))?;
        let cas = Cas::open(&root)?;
        Ok(Self { root, cas })
    }

    /// The default directory of the image store.
    pub fn default_root() -> PathBuf {
        if let Some(root) = std::env::var_os("DELONIX_ROOT") {
            return PathBuf::from(root);
        }
        // Rootless (A13): without privileges, root's store (`/var/lib/delonix`)
        // is not writable → use the user's one (`$XDG_DATA_HOME/delonix`).
        // `is_rootless()` (not `geteuid()==0`) so a NESTED user namespace — euid 0
        // but no write to `/var/lib/delonix` — also lands in the user's store,
        // consistent with `ContainerStore::default_root`.
        if delonix_node::is_rootless() {
            let base = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
                .unwrap_or_else(|| PathBuf::from("."));
            return base.join("delonix");
        }
        PathBuf::from("/var/lib/delonix")
    }

    /// What `img`'s config declares beyond [`ImageConfig`].
    pub fn declared(&self, img: &Image) -> Declared {
        self.cas
            .read(&img.id)
            .map(|b| Declared::from_config_blob(&b))
            .unwrap_or_default()
    }

    /// When and how `img` was built, from its config blob.
    pub fn built(&self, img: &Image) -> Built {
        let blob = self.cas.read(&img.id);
        blob.map(|b| Built::from_config_blob(&b))
            .unwrap_or_default()
    }

    /// Access to the underlying CAS.
    pub fn cas(&self) -> &Cas {
        &self.cas
    }

    /// The root of the store.
    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.root.join("images").join(format!("{}.json", strip(id)))
    }

    /// Tags to store for an image with this `id`: the new one first, and
    /// then those that ALREADY exist for the same `id` (identical content ⇒ same id,
    /// can have several tags — like Docker). Avoids losing the previous tag when
    /// two builds produce the same config (e.g. a cache hit in the same second).
    pub(crate) fn merged_tags(&self, id: &str, new_tag: &str) -> Vec<String> {
        self.merged_tags_all(id, std::slice::from_ref(&new_tag.to_string()))
    }

    /// [`merged_tags`] for an archive that carries SEVERAL names for the same
    /// image, which is what `image load` gets.
    ///
    /// **`load` did not merge at all, and that lost names nobody asked to lose.**
    /// It stored the archive's `repo_tags` verbatim and `save` writes the whole
    /// record, so loading an archive of an image already present replaced its
    /// name list. Measured 2026-09-10: a store holding `alpine:3.20` and
    /// `mirror/app:v1` (same id — same content), plus `image load` of a `save` of
    /// `mirror/app:v1`, was left holding `mirror/app:v1` alone. `alpine:3.20`
    /// was gone, and with it whatever a manifest, a compose file or a running
    /// node referred to by that name — on an offline node, that is a `run` that
    /// can no longer resolve its image.
    ///
    /// `load` is the one verb an operator reads as purely additive. The rule this
    /// restores is docker's: identical content is one id with several names, and
    /// bringing in one name never removes another. A name that belongs to a
    /// DIFFERENT id still moves — `enforce_tag_uniqueness` keeps doing that, and
    /// that one is intended.
    pub(crate) fn merged_tags_all(&self, id: &str, new_tags: &[String]) -> Vec<String> {
        let mut tags: Vec<String> = Vec::new();
        // An empty name is an image without one, not one called `:latest`.
        for t in new_tags.iter().filter(|t| !t.is_empty()) {
            let t = normalise_tag(t);
            if !tags.contains(&t) {
                tags.push(t);
            }
        }
        if let Ok(data) = fs::read(self.record_path(id)) {
            if let Ok(existing) = serde_json::from_slice::<Image>(&data) {
                for t in existing.repo_tags {
                    if !tags.contains(&t) {
                        tags.push(t);
                    }
                }
            }
        }
        tags
    }

    /// Persists an image (atomic write).
    pub fn save(&self, img: &Image) -> Result<()> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let p = self.record_path(&img.id);
        // One scratch name per writer: two pulls of the same image in parallel
        // (or two layers' threads recording it) used to share `<id>.tmp`, and one
        // could rename the other's half-written file into place.
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = p.with_extension(format!("{}-{n}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec_pretty(img)?)?;
        if let Err(e) = fs::rename(&tmp, &p) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// Records `img` unless the record on disk already says the same thing,
    /// ignoring `created_unix`. A warm pull re-resolves an image that is already
    /// here; rewriting its record changed nothing but the timestamp, and cost a
    /// scan of every other record to re-check tag uniqueness. Returns whether it
    /// wrote. When it does write, the tag still moves off any other image.
    pub fn save_if_changed(&self, img: &Image) -> Result<bool> {
        let unchanged = fs::read(self.record_path(&img.id))
            .ok()
            .and_then(|b| serde_json::from_slice::<Image>(&b).ok())
            .is_some_and(|mut old| {
                old.created_unix = img.created_unix;
                match (serde_json::to_value(&old), serde_json::to_value(img)) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => false,
                }
            });
        if unchanged {
            return Ok(false);
        }
        self.enforce_tag_uniqueness(img)?;
        self.save(img)?;
        Ok(true)
    }

    /// Lists all images, from newest to oldest.
    pub fn list(&self) -> Result<Vec<Image>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.root.join("images"))? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(img) = serde_json::from_slice::<Image>(&bytes) {
                        out.push(img);
                    }
                }
            }
        }
        out.sort_by_key(|i| std::cmp::Reverse(i.created_unix));
        Ok(out)
    }

    /// Resolves `name:tag`, `name` (→`:latest`) or an id prefix.
    ///
    /// A tag is an exact, unique key (`enforce_tag_uniqueness`), so a tag match
    /// wins outright. Failing that, the name is read as an id PREFIX — and here
    /// Docker's rule holds: a prefix that matches MORE than one image is
    /// AMBIGUOUS and is refused, never resolved to whichever happened to be
    /// first in the list (the old `starts_with` returned an arbitrary image, so
    /// `image rm ab` could delete the wrong one). The refusal is an
    /// invalid-argument (fix the argument: give a longer prefix), deliberately
    /// NOT a "not found" — a caller that swallows misses (the idempotent CRI
    /// `RemoveImage`) must still see the ambiguity.
    pub fn resolve(&self, name: &str) -> Result<Image> {
        let want = normalise_tag(name);
        let all = self.list()?;
        if let Some(img) = all.iter().find(|img| img.repo_tags.contains(&want)) {
            return Ok(img.clone());
        }
        // An image pulled by `name:tag@sha256:…` is stored under that reference
        // and LISTED as `name:tag`, so the name `image ls` shows has to resolve
        // (#1081). Only when no image carries `name:tag` exactly, and only when
        // ONE image carries it pinned: two digests behind the same tag is a
        // question the caller answers with the digest or the id.
        if !want.contains('@') {
            let pinned: Vec<&Image> = all
                .iter()
                .filter(|img| {
                    let named = |t: &String| {
                        split_platform_tag(t).is_none() && tag_without_digest(t) == want
                    };
                    img.repo_tags.iter().any(named)
                })
                .collect();
            match pinned.as_slice() {
                [one] => return Ok((*one).clone()),
                [a, b, ..] => {
                    return Err(delonix_model::Error::Invalid(format!(
                    "image {name:?} names {} pinned images ({}, {}…) — use the digest or the id",
                    pinned.len(),
                    a.short_id(),
                    b.short_id(),
                ))
                    .into())
                }
                [] => {}
            }
        }
        let key = strip(name);
        let mut hits = all
            .iter()
            .filter(|img| !key.is_empty() && strip(&img.id).starts_with(key));
        match (hits.next(), hits.next()) {
            (Some(img), None) => Ok(img.clone()),
            (Some(a), Some(b)) => {
                // A short list is enough to disambiguate by hand; the full set
                // could be long and the first two already prove the point.
                let more = if hits.next().is_some() { ", …" } else { "" };
                Err(delonix_model::Error::Invalid(format!(
                    "image prefix {name:?} is ambiguous: matches {}, {}{more} — use a longer prefix",
                    a.short_id(),
                    b.short_id(),
                ))
                .into())
            }
            _ => Err(Error::NoSuchImage(name.to_string())),
        }
    }

    /// Ensures each tag of `img` points ONLY to `img`: removes it from
    /// any OTHER record that still has it (and deletes the record if it is left with no
    /// tags). This is what makes a re-tag MOVE the tag (like Docker), instead
    /// of leaving it pointing to two images.
    pub(crate) fn enforce_tag_uniqueness(&self, img: &Image) -> Result<()> {
        let tags: std::collections::HashSet<&String> = img.repo_tags.iter().collect();
        for other in self.list()? {
            if other.id == img.id {
                continue;
            }
            let kept: Vec<String> = other
                .repo_tags
                .iter()
                .filter(|t| !tags.contains(t))
                .cloned()
                .collect();
            if kept.len() == other.repo_tags.len() {
                continue; // nothing to remove
            }
            if kept.is_empty() {
                let _ = fs::remove_file(self.record_path(&other.id));
            } else {
                let mut moved = other.clone();
                moved.repo_tags = kept;
                self.save(&moved)?;
            }
        }
        Ok(())
    }

    /// Adds a new tag to an existing image (moving it from another
    /// image if it is already there — the tag stays unique).
    pub fn tag(&self, source: &str, new_tag: &str) -> Result<()> {
        refuse_digest_name(new_tag)?;
        check_reference(new_tag)?;
        let mut img = self.resolve(source)?;
        let tag = normalise_tag(new_tag);
        if !img.repo_tags.contains(&tag) {
            img.repo_tags.push(tag);
        }
        self.enforce_tag_uniqueness(&img)?;
        self.save(&img)?;
        Ok(())
    }

    /// Every name a loaded archive offers, refused if one carries a digest.
    pub fn check_loaded_names(names: &[String]) -> Result<()> {
        names.iter().try_for_each(|n| refuse_digest_name(n))
    }

    /// Whether [`remove`](Self::remove) called with `name` would drop only a
    /// NAME and leave the content — i.e. the image answers to another name too.
    ///
    /// The same predicate `remove` branches on, read from one place so the two
    /// cannot disagree. `image rm` asks it before refusing an image in use
    /// (#808): untagging a second name never takes away what a container needs
    /// to be recreated, so refusing it was wrong, and so was telling the
    /// operator that `--force` would make the image unusable — on this path
    /// `--force` untags exactly like the plain call does.
    pub fn removes_only_a_tag(&self, name: &str) -> Result<bool> {
        let img = self.resolve(name)?;
        let want = normalise_tag(name);
        Ok(img.repo_tags.len() > 1 && img.repo_tags.contains(&want))
    }

    /// Removes a tag; if it is the last one, deletes the image record.
    pub fn remove(&self, name: &str) -> Result<String> {
        let mut img = self.resolve(name)?;
        let want = normalise_tag(name);
        let id = img.short_id();
        // The stored tag `want` names: itself, or its digest-pinned form (#1081).
        let stored = img
            .repo_tags
            .iter()
            .find(|t| **t == want || (!want.contains('@') && tag_without_digest(t) == want))
            .cloned();
        if let (true, Some(stored)) = (img.repo_tags.len() > 1, stored) {
            img.repo_tags.retain(|t| *t != stored);
            self.save(&img)?;
            Ok(format!("untagged: {stored}"))
        } else {
            // A concurrent RemoveImage may have deleted this record between our
            // `resolve` above and here: ENOENT then means the image is already
            // gone, which is exactly the idempotent outcome the CRI contract
            // wants — not a raw I/O failure to surface as `Internal` (CRI-F1,
            // critest «simultaneous RemoveImage calls»).
            match fs::remove_file(self.record_path(&img.id)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            Ok(format!("deleted: {id}"))
        }
    }
}

/// A stored tag without the digest that pins it: `name:tag@sha256:…` →
/// `name:tag`. A tag with no digest, or a `name@sha256:…` with no tag, comes back
/// unchanged. PURE.
pub fn tag_without_digest(t: &str) -> &str {
    match t.split_once('@') {
        Some((before, _))
            if before
                .rsplit('/')
                .next()
                .is_some_and(|last| last.contains(':')) =>
        {
            before
        }
        _ => t,
    }
}

/// Normalises an image name: `alpine` → `alpine:latest`.
pub fn normalise_tag(name: &str) -> String {
    if name.contains(':') || name.contains('@') {
        name.to_string()
    } else {
        format!("{name}:latest")
    }
}

/// The local name of `reference` for ANOTHER architecture than this host's:
/// `busybox:1.36` for amd64 is `busybox:1.36+linux-amd64`.
///
/// One tag names one image here, so pulling a second architecture under the
/// plain tag took it from the first, and every later `run` of it went through
/// the emulator with no message (#1760). `+` is not legal in a tag, so no
/// registry name can collide with this one. PURE.
pub fn platform_tag(reference: &str, arch: &str) -> String {
    format!("{}+linux-{arch}", normalise_tag(reference))
}

/// The local name a pull of `reference` recorded `img` under. PURE.
pub fn pulled_name(reference: &str, img: &Image) -> String {
    let other = platform_tag(reference, &img.config.architecture);
    if img.repo_tags.contains(&other) {
        other
    } else {
        reference.to_string()
    }
}

/// The reference and the architecture a [`platform_tag`] was made of. PURE.
pub fn split_platform_tag(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once("+linux-")
        .filter(|(reference, arch)| !reference.is_empty() && !arch.is_empty())
}

/// The current instant in Unix seconds.
pub use delonix_node::now_unix;

/// A name with `@` is a DIGEST pin (`nginx@sha256:…`), and a local match on it
/// is trusted as that content: `run`/the CRI take the local image instead of
/// pulling. A name is only a name — `image tag` and `image load` used to
/// accept one, so a third-party archive claiming `nginx@sha256:<real digest>`
/// ran in place of the pinned image. Docker refuses both. PURE.
pub(crate) fn refuse_digest_name(name: &str) -> Result<()> {
    if name.contains('@') {
        return Err(Error::Engine(delonix_model::Error::Invalid(format!(
            "'{name}' carries a digest — a tag cannot claim one; pull the image by digest \
             instead"
        ))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1081: an image pulled as `name:tag@digest` resolves and is removed by
    /// the `name:tag` that `image ls` shows; two pinned images behind one tag
    /// are refused rather than guessed.
    #[test]
    fn a_digest_pinned_tag_resolves_by_the_name_ls_shows() {
        let (st, _d) = store();
        let pinned = "docker.io/library/python:3.12-slim@sha256:44cf";
        st.save(&image(
            "sha256:1111",
            &[pinned, "docker.io/library/python@sha256:44cf"],
            1,
        ))
        .unwrap();
        assert_eq!(
            st.resolve("docker.io/library/python:3.12-slim").unwrap().id,
            "sha256:1111"
        );
        assert_eq!(
            st.remove("docker.io/library/python:3.12-slim").unwrap(),
            format!("untagged: {pinned}")
        );
        st.save(&image("sha256:2222", &["x/app:1@sha256:aa"], 2))
            .unwrap();
        st.save(&image("sha256:3333", &["x/app:1@sha256:bb"], 3))
            .unwrap();
        let e = st.resolve("x/app:1").unwrap_err().to_string();
        assert!(e.contains("pinned images"), "{e}");
        assert_eq!(
            tag_without_digest("reg:5000/a@sha256:cc"),
            "reg:5000/a@sha256:cc"
        );
        assert_eq!(tag_without_digest("reg:5000/a:2@sha256:cc"), "reg:5000/a:2");
    }

    fn store() -> (ImageStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (ImageStore::open(dir.path()).unwrap(), dir)
    }

    fn image(id: &str, tags: &[&str], created: u64) -> Image {
        Image {
            id: id.into(),
            repo_tags: tags.iter().map(|t| t.to_string()).collect(),
            layers: vec!["sha256:aa".into()],
            config: ImageConfig::default(),
            created_unix: created,
        }
    }

    /// A tag cannot claim a digest: a local match on `name@sha256:…` is
    /// trusted as that exact content.
    #[test]
    fn a_tag_cannot_carry_a_digest() {
        let (s, _dir) = store();
        s.save(&image("sha256:01", &["evil:1"], 100)).unwrap();
        let pin = "nginx@sha256:0000000000000000000000000000000000000000000000000000000000000000";
        assert!(s.tag("evil:1", pin).is_err());
        assert!(
            s.resolve(pin).is_err(),
            "the pin must not resolve to the local image"
        );
        assert!(ImageStore::check_loaded_names(&[pin.to_string()]).is_err());
        assert!(ImageStore::check_loaded_names(&["nginx:1.27".to_string()]).is_ok());
    }

    /// `image rm` refuses an image a container still needs. It asks this first
    /// (#805's sibling, #808), because dropping one of several names takes
    /// nothing away — the content and the record stay, under the other name.
    #[test]
    fn removes_only_a_tag_is_true_for_a_second_name_and_false_for_the_last() {
        let (s, _dir) = store();
        s.save(&image("sha256:01", &["alpine:3.19", "l3x:v1"], 100))
            .unwrap();

        assert!(
            s.removes_only_a_tag("l3x:v1").unwrap(),
            "the image answers to another name, so this only untags"
        );
        assert!(
            s.removes_only_a_tag("alpine:3.19").unwrap(),
            "symmetric: either of the two names is just a name"
        );

        let (s2, _dir2) = store();
        s2.save(&image("sha256:02", &["only:1"], 100)).unwrap();
        assert!(
            !s2.removes_only_a_tag("only:1").unwrap(),
            "the last name going means the content goes with it"
        );
    }

    /// The property that keeps the refusal honest as the code moves: whatever
    /// `removes_only_a_tag` promises, `remove` must then do. They branch on the
    /// same predicate, and this is what would catch them drifting apart.
    #[test]
    fn remove_does_what_removes_only_a_tag_predicted() {
        let (s, _dir) = store();
        s.save(&image("sha256:01", &["alpine:3.19", "l3x:v1"], 100))
            .unwrap();

        assert!(s.removes_only_a_tag("l3x:v1").unwrap());
        assert_eq!(s.remove("l3x:v1").unwrap(), "untagged: l3x:v1");
        assert!(
            s.resolve("alpine:3.19").is_ok(),
            "the content survived under the name that was left"
        );

        assert!(
            !s.removes_only_a_tag("alpine:3.19").unwrap(),
            "now it is the last name"
        );
        assert_eq!(s.remove("alpine:3.19").unwrap(), "deleted: 01");
        assert!(s.resolve("alpine:3.19").is_err(), "and the record is gone");
    }

    /// CRI-F1 (critest «should not fail on simultaneous RemoveImage calls»): two
    /// `remove` racing on the same single-named image. Both may pass `resolve`
    /// and reach `remove_file`; the loser hits ENOENT on the record. That is the
    /// idempotent outcome the CRI contract wants — NEVER a raw I/O error. Before
    /// the fix the loser surfaced `No such file or directory`, which the CRI
    /// layer turned into `Internal`.
    #[test]
    fn concurrent_remove_never_surfaces_a_raw_io_enoent() {
        for _ in 0..64 {
            let dir = tempfile::tempdir().unwrap();
            let s = ImageStore::open(dir.path()).unwrap();
            s.save(&image("sha256:dup", &["dup:latest"], 1)).unwrap();
            let p = dir.path().to_path_buf();
            let other =
                std::thread::spawn(move || ImageStore::open(&p).unwrap().remove("dup:latest"));
            let a = s.remove("dup:latest");
            let b = other.join().unwrap();
            for r in [a, b] {
                if let Err(e) = r {
                    let m = e.to_string();
                    assert!(
                        !m.contains("No such file or directory"),
                        "RemoveImage leaked a raw I/O ENOENT instead of idempotent success: {m}"
                    );
                }
            }
            assert!(
                s.resolve("dup:latest").is_err(),
                "the image is gone after the race"
            );
        }
    }

    /// A warm pull records the same image again with a new `created_unix`.
    /// Nothing else changed, so nothing is written — the record on disk keeps
    /// its bytes.
    #[test]
    fn an_unchanged_record_is_not_rewritten() {
        let (s, _dir) = store();
        assert!(s
            .save_if_changed(&image("sha256:01", &["a:1"], 100))
            .unwrap());
        let path = s.record_path("sha256:01");
        let before = fs::read(&path).unwrap();
        assert!(!s
            .save_if_changed(&image("sha256:01", &["a:1"], 200))
            .unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// A record that DID change is written, and the tag still moves off any
    /// other image that held it — the check the fast path skips only when
    /// there is nothing to move.
    #[test]
    fn a_changed_record_is_written_and_its_tag_still_moves() {
        let (s, _dir) = store();
        s.save_if_changed(&image("sha256:01", &["app:v1"], 1))
            .unwrap();
        assert!(s
            .save_if_changed(&image("sha256:02", &["app:v1"], 2))
            .unwrap());
        assert_eq!(s.resolve("app:v1").unwrap().id, "sha256:02");
        assert!(
            !s.record_path("sha256:01").exists(),
            "the image left with no tag must be gone"
        );
    }

    /// Id-prefix resolution refuses an AMBIGUOUS prefix (Docker's rule) instead
    /// of returning an arbitrary first match, and still resolves a prefix unique
    /// to one image. A tag match keeps priority over any prefix.
    #[test]
    fn an_ambiguous_id_prefix_is_refused_and_a_unique_one_resolves() {
        let (s, _dir) = store();
        s.save(&image("sha256:ab11cd", &["one:1"], 100)).unwrap();
        s.save(&image("sha256:ab22ef", &["two:1"], 200)).unwrap();

        // "ab" prefixes both ids: ambiguous, and NOT a not-found — a caller that
        // swallows misses must still see this.
        let err = s
            .resolve("ab")
            .expect_err("a prefix matching two images is ambiguous");
        assert!(!err.is_not_found(), "ambiguity is not «not found»: {err}");
        let msg = err.to_string();
        assert!(msg.contains("ambiguous"), "{msg}");

        // A prefix unique to one image resolves to exactly that image.
        assert_eq!(s.resolve("ab11").unwrap().id, "sha256:ab11cd");
        assert_eq!(s.resolve("ab22").unwrap().id, "sha256:ab22ef");

        // A tag still wins outright, even though both ids share the "ab" prefix.
        assert_eq!(s.resolve("one:1").unwrap().id, "sha256:ab11cd");
    }

    /// `save` leaves no scratch file behind.
    #[test]
    fn save_leaves_no_scratch_file() {
        let (s, dir) = store();
        s.save(&image("sha256:01", &["a:1"], 1)).unwrap();
        let stray: Vec<_> = fs::read_dir(dir.path().join("images"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(stray.is_empty(), "{stray:?}");
    }

    #[test]
    fn an_image_without_a_name_is_not_called_latest() {
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::open(dir.path()).unwrap();
        assert!(store.merged_tags("sha256:none", "").is_empty());
    }
}
