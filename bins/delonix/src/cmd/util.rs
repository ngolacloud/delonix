//! Helpers shared by several command groups (`container`, `image`,
//! `build`) — state root, opening the stores, image resolution, and the
//! rootless-flat vs root-overlay logic for preparing the rootfs.

use std::path::PathBuf;

use delonix_compute::Container;
use delonix_linux::{self as runtime};
use delonix_model::{Error, Result};
use delonix_oci::{Image, ImageStore};
use delonix_state::Store;

/// The runtime's state root: `$DELONIX_ROOT` or the `ImageStore` default.
pub(crate) fn state_root() -> PathBuf {
    std::env::var_os("DELONIX_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(ImageStore::default_root)
}

pub(crate) fn open_stores() -> Result<(ImageStore, Store)> {
    let (images, store) = open_stores_read()?;
    // The daemonless engine's opportunistic startup GC. This is the first use of
    // the container store in any command that touches state, so it is where the
    // sweep of orphan cgroup leaves a crashed engine left behind is hung — run
    // once per process, best-effort, so a crash/OOM no longer needs a manual
    // `system prune` to reclaim them. See `prune::gc_orphan_cgroup_leaves_once`.
    //
    // Only on the DEFAULT root (#1072). The cgroup bases it sweeps do not depend
    // on `DELONIX_ROOT`, and a second root (a test, CI, a sandbox) has a store that
    // does not know the main root's containers: its GC read their empty leaves —
    // one being created, limits already written, no process yet — as orphans.
    if gc_applies_to(&state_root(), &ImageStore::default_root()) {
        super::prune::gc_orphan_cgroup_leaves_once(&store);
    }
    Ok((images, store))
}

/// The stores, with NO side effect on the host: what a read-only command
/// (`manifest validate`, `stack validate`) opens (#1072). `open_stores` is this
/// plus the startup GC.
pub(crate) fn open_stores_read() -> Result<(ImageStore, Store)> {
    let root = state_root();
    let images = ImageStore::open(&root)?;
    let store = Store::open(root.join("containers"))?;
    Ok((images, store))
}

/// Whether the startup cgroup GC may run for a process on `root`: only when it
/// is the default root, compared after resolving links so an explicit
/// `DELONIX_ROOT` that names the default still counts. PURE but for the
/// canonicalisation.
pub(crate) fn gc_applies_to(root: &std::path::Path, default: &std::path::Path) -> bool {
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(root) == canon(default)
}

/// The HTTP client builder for an address this engine published itself:
/// `127.0.0.1`, or a container on one of its own networks.
///
/// `reqwest` reads `HTTP_PROXY`/`HTTPS_PROXY` from the environment and sends
/// loopback through them too, unless `NO_PROXY` says otherwise. A proxy cannot
/// reach this host's loopback, so behind one a healthy product read as "never
/// answered", and a request with a login on it went to the proxy.
pub(crate) fn local_http() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().no_proxy()
}

/// Resolve a local image; if missing, pull it from the registry.
pub(crate) fn resolve_or_pull(images: &ImageStore, reference: &str) -> Result<Image> {
    resolve_or_pull_with_creds(images, reference, None)
}

/// Like [`resolve_or_pull`], with credentials supplied by the CALLER instead of
/// read from the machine's credential vault.
///
/// The vault (`delonix image login`) is per-MACHINE state: it works, and it is
/// exactly what a manifest cannot carry. A `kind: Image` naming a private
/// registry had no way to say which credential to use, so applying it on a
/// fresh host failed with an authentication error about a registry the manifest
/// never mentioned a credential for — the manifest was not self-contained, and
/// nothing in it said so.
///
/// `None` keeps the vault path byte-for-byte, which is what every existing
/// caller gets.
pub(crate) fn resolve_or_pull_with_creds(
    images: &ImageStore,
    reference: &str,
    creds: Option<(String, String)>,
) -> Result<Image> {
    if let Ok(img) = images.resolve(reference) {
        return Ok(img);
    }
    // The name a container run with `--platform` is recorded under.
    if let Some((base, arch)) = delonix_oci::image::split_platform_tag(reference) {
        return resolve_or_pull_platform(images, base, Some(arch));
    }
    announce_pull(reference);
    pull_with_layer_progress(images, reference, creds, None)
}

/// The pull every CLI path shares, drawing the per-layer `docker pull`-style
/// block (`output::PullRenderer`) as it goes. BUG FOUND live: `container run`
/// with an absent image printed «pulling nginx…» and then NOTHING until the
/// container started — a multi-hundred-MB download indistinguishable from a
/// hang, while `image pull` of the same reference already drew a bar. One
/// pull, one experience.
pub(crate) fn pull_with_layer_progress(
    images: &ImageStore,
    reference: &str,
    creds: Option<(String, String)>,
    platform: Option<&str>,
) -> Result<Image> {
    pull_pinned_with_layer_progress(images, reference, creds, platform).map(|p| p.image)
}

/// What [`pull_pinned_with_layer_progress`] pulled: the image, the reference
/// it actually came from (the distroless fallback can change it) and the
/// digest of the manifest it read there.
pub(crate) struct Pulled {
    pub(crate) image: Image,
    pub(crate) reference: String,
    pub(crate) manifest_digest: String,
}

/// [`pull_with_layer_progress`], also saying WHICH manifest it pulled — what
/// a `--verify` after the pull has to check, instead of asking the tag a
/// second time (see `delonix_oci::registry::PulledImage::manifest_digest`).
pub(crate) fn pull_pinned_with_layer_progress(
    images: &ImageStore,
    reference: &str,
    creds: Option<(String, String)>,
    platform: Option<&str>,
) -> Result<Pulled> {
    match pull_once(images, reference, creds.clone(), platform) {
        Ok(pulled) => Ok(pulled),
        // Distroless-by-default never becomes distroless-or-nothing. A
        // RECOGNISED distroless image that is genuinely absent — not a
        // network or auth failure, which must still surface — falls back to
        // the conventional base carrying the same runtime, loudly (the harness
        // forbids a silent base swap). Only not-found (the OCI
        // `NoSuchImage`/`NotVisible` → `Dx::NotFound` mapping) qualifies; the
        // fallback target is not distroless, so there is no second retry.
        //
        // The check is on `code()`, not `matches!(e, Error::NotFound(_))`: the
        // registry path wraps the error in `Error::Coded { .. }` to keep the OCI
        // error number (DX-4401), so a direct variant match misses it. `code()`
        // unwraps `Coded` and returns the shared `DX_NOT_FOUND` for both
        // `NotFound` and `VmNotFound`.
        Err(e) => {
            if e.code() == "DX_NOT_FOUND" {
                if let Some(fallback) = super::distroless::fallback_for(reference) {
                    eprintln!(
                        "{}",
                        super::po::tf(
                            "distroless image {reference} not found; falling back to {fallback}",
                            &[("reference", reference), ("fallback", fallback)],
                        )
                    );
                    return pull_once(images, fallback, creds, platform);
                }
            }
            Err(e)
        }
    }
}

/// One pull attempt, drawing the per-layer progress block. Split out of
/// [`pull_with_layer_progress`] so the distroless fallback can make a second,
/// clean attempt against the conventional base without re-entering the fallback
/// logic (the fallback target is never itself distroless).
/// Set by `pull --quiet`: no progress, only the id on stdout.
pub(crate) static QUIET_PULL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn pull_once(
    images: &ImageStore,
    reference: &str,
    creds: Option<(String, String)>,
    platform: Option<&str>,
) -> Result<Pulled> {
    let quiet = QUIET_PULL.load(std::sync::atomic::Ordering::Relaxed);
    let renderer = super::output::PullRenderer::new();
    let on_event = |ev: delonix_oci::registry::PullEvent<'_>| {
        if !quiet {
            renderer.handle(ev)
        }
    };
    let pulled = delonix_oci::registry::pull_image_with_events(
        images,
        reference,
        creds,
        platform,
        Some(&on_event),
    );
    match pulled {
        Ok(pulled) => {
            renderer.finish();
            super::scan::admit_pulled(images, reference, &pulled.manifest_digest, &pulled.image)?;
            Ok(Pulled {
                image: pulled.image,
                reference: reference.to_string(),
                manifest_digest: pulled.manifest_digest,
            })
        }
        // Settle the block BEFORE the error prints: unfinished layers get a
        // red ✗ instead of freezing mid-bar under the error message.
        Err(e) => {
            renderer.abort();
            Err(e.into())
        }
    }
}

/// The line a pull prints before it starts. English in the source, Portuguese
/// from the catalogue: written by hand in Portuguese, this line came out
/// translated on a CLI the user had set to English — the debt v0.32.2 removed
/// from 380 places.
pub(crate) fn announce_pull(reference: &str) {
    eprintln!(
        "{}",
        super::po::tf("pulling {reference}…", &[("reference", reference)])
    );
}

/// Like [`resolve_or_pull`], but arch-aware (`--platform`): `platform: None`
/// is byte-for-byte today's behavior (any local match wins, arch untouched).
/// `Some(arch)` only reuses a local match if its OWN recorded
/// `config.architecture` is that arch — a miss OR an arch mismatch always
/// forces a fresh registry pull for that arch. Deliberately conservative (a
/// network round-trip on any ambiguity) rather than half-implementing a
/// multi-arch-aware local cache index: a locally-tagged image silently
/// resolving to the WRONG arch under `--platform` would be a much worse
/// failure mode than an extra pull. An architecture that is not this host's is
/// kept under a name of its own (`delonix_oci::image::platform_tag`).
pub(crate) fn resolve_or_pull_platform(
    images: &ImageStore,
    reference: &str,
    platform: Option<&str>,
) -> Result<Image> {
    let Some(arch) = platform else {
        return resolve_or_pull(images, reference);
    };
    if let Some((_, img)) = local_for_platform(images, reference, arch) {
        return Ok(img);
    }
    eprintln!(
        "{}",
        super::po::tf(
            "pulling {reference} (linux/{arch})…",
            &[("reference", reference), ("arch", arch)],
        )
    );
    pull_with_layer_progress(images, reference, None, Some(arch))
}

/// The local image of `reference` for `arch`, and the name it is found under.
pub(crate) fn local_for_platform(
    images: &ImageStore,
    reference: &str,
    arch: &str,
) -> Option<(String, Image)> {
    [
        reference.to_string(),
        delonix_oci::image::platform_tag(reference, arch),
    ]
    .into_iter()
    .find_map(|name| {
        let img = images.resolve(&name).ok()?;
        (img.config.architecture == arch).then_some((name, img))
    })
}

/// Effective command (pure function): ENTRYPOINT + (the user's args, otherwise the
/// image's CMD) — the same semantics as Docker/OCI (`run <cmd>` replaces the CMD, not
/// the ENTRYPOINT).
pub(crate) use delonix_compute::run::compose_command;

/// Like [`compose_command`], but from the image's config.
pub(crate) fn effective_command(img: &Image, user: &[String]) -> Vec<String> {
    compose_command(&img.config.entrypoint, &img.config.cmd, user)
}

/// Locates a container by ID prefix or by exact name.
///
/// BUG FOUND: this used to be `.find(...)` on the id-prefix/exact-name
/// predicate, returning the FIRST match from `store.list()` (created-desc
/// order) — an ambiguous short prefix silently resolved to the newest
/// matching container instead of erroring, unlike Docker/Podman ("multiple
/// IDs found"). Destructive verbs (`stop`/`rm`) all resolve through this, so
/// an ambiguous prefix could silently act on the wrong container. Fixed:
/// an exact id or exact name match wins outright (unambiguous by
/// definition); otherwise every prefix match is collected, and more than
/// one is a hard error listing the candidates.
pub(crate) fn find(store: &Store, q: &str) -> Result<Container> {
    let all = store.list()?;
    // `<namespace>/<name>` — the unambiguous form, needed since names are only
    // unique WITHIN a namespace (ADR-0011 §3). Tried first so a container whose
    // name legitimately contains no slash can never shadow it.
    if let Some((ns, name)) = q.split_once('/') {
        return all
            .into_iter()
            .find(|c| c.namespace == ns && c.name == name)
            .ok_or_else(|| Error::coded(4101, Error::NotFound(format!("container: {q}"))));
    }
    if let Some(c) = all.iter().find(|c| c.id == q) {
        return Ok(c.clone());
    }
    // A bare name may now match in SEVERAL namespaces — two tenants are allowed
    // to both own `db`. Picking one would be picking a tenant, and every
    // destructive verb (`stop`, `rm`) resolves through here, so this refuses and
    // names them instead. A name unique on the node — every node not using
    // namespaces — behaves exactly as before.
    let by_name: Vec<Container> = all.iter().filter(|c| c.name == q).cloned().collect();
    if by_name.len() == 1 {
        return Ok(by_name.into_iter().next().unwrap());
    }
    if by_name.len() > 1 {
        let mut opts: Vec<String> = by_name
            .iter()
            .map(|c| format!("{}/{}", c.namespace, c.name))
            .collect();
        opts.sort();
        return Err(Error::Invalid(format!(
            "{}: {q} ({})",
            super::po::t(
                "this name exists in several namespaces — qualify it as <namespace>/<name>"
            ),
            opts.join(", ")
        )));
    }
    let mut matches: Vec<Container> = all.into_iter().filter(|c| c.id.starts_with(q)).collect();
    match matches.len() {
        // BUG FOUND while classifying exit codes: this said `Error::Invalid`,
        // so EVERY container verb that resolves through here (`inspect`,
        // `stop`, `rm`, `logs`, `exec`, `describe`, `port`, `wait`, ...)
        // reported «it does not exist» as «your argument is wrong» and came
        // back as the generic exit 1 — while `volumes`/`network`/`secret`/`vm`
        // already answered `NotFound`. It also phrased the very same condition
        // differently from `Store::load`, which has always said
        // `no such container: <id>`. Both fixed by using that one wording.
        //
        // The AMBIGUOUS case below stays `Invalid` on purpose, and the
        // difference is the caller's next move: a prefix matching three
        // containers is a bad argument to fix, not a resource to create.
        0 => Err(Error::coded(
            4101,
            Error::NotFound(format!("container: {q}")),
        )),
        1 => Ok(matches.remove(0)),
        _ => {
            let ids: Vec<&str> = matches
                .iter()
                .map(|c| super::container::short_id(&c.id))
                .collect();
            Err(Error::Invalid(format!(
                "{}: {q} ({})",
                super::po::t("multiple containers match this prefix"),
                ids.join(", ")
            )))
        }
    }
}

/// Prepares a FLAT rootfs (full copy of the image) for a container whose tree
/// the HOST has to read and write directly. Kept for `build` alone.
///
/// A build's work container is the one case where the flat copy earns its cost:
/// `COPY` writes into the tree from the host, `FROM <stage>` clones it with
/// `cp -a`, and `commit_flat_rootfs` packs it — all from outside any namespace,
/// where an overlay mounted by the container's init is not visible. It is also
/// the case where duplication does not accumulate: the work container is
/// removed when the stage ends, unlike the long-lived containers that made 21
/// copies of the same image sit on this disk at once.
///
/// Do NOT reach for this for `run`. That is what [`prepare_rootfs`] is for, and
/// the difference between them is the 39 GiB.
pub(crate) fn prepare_rootfs_flat(images: &ImageStore, img: &Image, id: &str) -> Result<String> {
    if runtime::is_rootless() {
        let rfs = images.root().join("containers").join(id).join("rootfs");
        images.export_rootfs(img, &rfs)?;
        Ok(rfs.to_string_lossy().into_owned())
    } else if img.layers.is_empty() {
        // `FROM scratch`: no image layer to serve as the overlay's lower, so the
        // ordinary `mount_rootfs` refuses it (DX-1410). A scratch build mounts an
        // empty base instead; `COPY`/`RUN` fill the upper, which `commit_upper`
        // then packs as the image's one layer. Without this the rootful commit
        // path committed a layerless image that `image save`/`push` rejected.
        Ok(images
            .mount_scratch_rootfs(id)?
            .to_string_lossy()
            .into_owned())
    } else {
        Ok(images.mount_rootfs(img, id)?.to_string_lossy().into_owned())
    }
}

/// Where a container's OWN writes live on disk — never the shared read-only
/// lower layers a `container ls -s` SIZE column must not double-count across
/// every container built from the same image. Same three-layout precedence as
/// [`ImageStore::existing_rootfs_path`], but pointed at the writable layer instead of the
/// (empty-on-host) mountpoint:
/// 1. `overlay-lowers` present → `upper/` (the writable layer; `merged/` is
///    only the mountpoint, shared/empty on the host).
/// 2. `rootfs/` present → the legacy flat copy IS the container's own full
///    footprint (nothing shared to exclude).
pub(crate) fn container_writable_dir(images: &ImageStore, id: &str) -> Option<PathBuf> {
    let base = images.root().join("containers").join(id);
    if base.join(ImageStore::LOWERS_FILE).exists() {
        return Some(base.join("upper"));
    }
    let p = base.join("rootfs");
    p.exists().then_some(p)
}

/// Converts a container's legacy FLAT rootfs into a shared overlay, if it has
/// one. Best-effort: any failure leaves the container exactly as it was.
///
/// # Why here, and why it is allowed to give up
///
/// Containers created before the layers were shared each carry a full private
/// copy of the image. There is no way to convert one WHILE IT RUNS — the process
/// `pivot_root`ed into that tree and holds open files in it, so swapping the
/// root is by definition recreating the process. What there IS, is the stop that
/// already happened: a `start` is the one moment the tree belongs to nobody, and
/// this costs the operator no downtime they were not already paying.
///
/// Everything here is therefore **opportunistic**. A migration that cannot run
/// is not an error to report — the container starts flat, exactly as it did
/// yesterday. What it must never do is prevent a start: that would trade a
/// container that wastes disk for one that does not come back.
///
/// The image is resolved LOCALLY (`ImageStore::resolve`) and never pulled. The
/// lower layers have to exist to migrate against, but going to a registry —
/// slowly, or failing on a node with no route out — during a `start` that would
/// otherwise succeed is not a trade this optimisation gets to make.
///
/// Runs inside the mapped userns (`reexec_mapped`) for two independent reasons:
/// whiteouts need `CAP_MKNOD`, and a flat rootfs may hold files owned by mapped
/// SUBUIDS (anything the container wrote as a non-zero uid), which the invoking
/// uid can neither move nor delete.
pub(crate) fn migrate_flat_to_overlay(images: &ImageStore, id: &str, image: &str) {
    let dir = images.root().join("containers").join(id);
    // Already shared, or nothing flat to convert. Also the fast path for every
    // ordinary start, which is why it is two `exists()` and no I/O beyond that.
    if !dir.join("rootfs").exists() || dir.join(ImageStore::LOWERS_FILE).exists() {
        return;
    }
    let Ok(img) = images.resolve(image) else {
        return; // image gone from the store — nothing to share against
    };
    let Ok(lowers) = images.lower_dirs(&img) else {
        return;
    };
    if lowers.is_empty() {
        return;
    }
    let body = lowers
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let pending = dir.join("overlay-lowers.pending");
    if std::fs::write(&pending, body).is_err() {
        return;
    }
    let d = dir.to_string_lossy().into_owned();
    if delonix_linux::reexec_mapped(&["__ovlmigrate", &d]) != Some(true) {
        // The helper reverts its own half; this only clears the marker it read,
        // so a later start finds the same clean starting point.
        let _ = std::fs::remove_file(&pending);
        return;
    }
    // The image's non-root owners, which this container has NEVER had: its flat
    // tree came from `apply_layer_flat`, which applies no ownership, and the
    // `chown_tree(…, USERNS_UID_BASE)` that followed the copy never did anything
    // (see `prepare_container_rootfs`) — so they are neither in the tree nor on
    // record, and without this a migrated container keeps starting with the
    // root-owned rootfs the flat copy gave it.
    //
    // AFTER the commit, and `let _` on purpose: this is step 5 of the order in
    // `ovlmigrate`, pure gain that may fail freely. A start must never fail for
    // it — a container with no index is exactly the container we had before.
    // `record_container_owners` refuses unless the commit actually happened, so
    // a helper that legitimately declined (nothing to migrate, or an incomplete
    // flat tree) and still exited 0 leaves its flat `rootfs/` without one.
    let _ = images.record_container_owners(&img, id);
}

/// Silences the engine's cgroup-delegation warning in every process spawned
/// from here on, on the grounds that it has ALREADY been printed once.
///
/// Call it only AFTER something has actually had the chance to warn. The
/// question «does this session have delegation» cannot be answered here and the
/// attempt to do so is a trap worth recording: `cgroup_limits_apply()` reports
/// `yes` in the CLI's own process while a container that re-execs into the
/// holder's userns has no delegation at all and warns — measured, the two
/// disagree on this very host. A guard that tested the parent and then silenced
/// the children would suppress a warning that is TRUE, which is strictly worse
/// than printing it three times.
///
/// So the process that knows is the one that tried: let the first child warn,
/// and silence its peers, which share its environment by construction.
///
/// SAFETY: callers are single-threaded at this point (between two container
/// spawns; a `Progress` spinner thread is joined when its step closes). The
/// value is read by re-exec'd CHILD processes, not by another thread here.
pub fn silence_cgroup_warning() {
    // SAFETY: see the function's doc: the callers are single-threaded here, and the value is
    // read by re-exec'd child processes, not by another thread of this one.
    unsafe {
        std::env::set_var("DELONIX_NO_CGROUP_WARN", "1");
    }
}

/// The error for `container logs` when the log file does not exist. The bare
/// ENOENT read as a broken store; the usual cause is benign and dated: a
/// container started in FOREGROUND by a delonix from before foreground
/// capture never wrote a log file at all.
pub(crate) fn no_logs_hint(name: &str, path: &std::path::Path, err: &std::io::Error) -> Error {
    Error::Invalid(super::po::tf(
        "no logs for {name} at {path}: {err} (a container started in foreground by an older delonix wrote no log file — restart it to begin capturing)",
        &[
            ("name", name),
            ("path", &path.display().to_string()),
            ("err", &err.to_string()),
        ],
    ))
}

/// The rule every `Error::NotFound` payload in this CLI obeys, asserted in one
/// place so the sites that prove it do not each restate it.
///
/// `Error::NotFound`'s Display is `no such {0}`. It became generic the day it
/// stopped hardcoding "container" — `delonix secret rm <missing>` really did
/// print "no such container: secret X" — and the generic form is what makes
/// the payload a **noun**: the Display supplies "no such ", the call-site
/// supplies the thing. A payload that brings its own "no such" renders
/// "no such no such route", which is what the operator read on 2026-11-30 from
/// the macOS launcher (`no such no machine "default" on this host`).
///
/// It checks both halves, because they fail apart: the WORDING (the rendered
/// sentence) and the CLASS (exit **4**, *does not exist* — a payload can read
/// perfectly while the variant is `Invalid` and the exit is 1, which is what
/// `net tunnel describe`/`rm` did).
/// Reads a signature public key, saying WHICH flag and WHICH file when it
/// cannot.
///
/// `std::fs::read_to_string(key)?` alone gave `I/O error: No such file or
/// directory (os error 2)` — no path, no flag, rc=74 — for a path the user had
/// just typed on the command line. Measured 2026-12-15 at all three CLI sites
/// that read one (`image pull --verify`, `image verify <PEM>` — positional
/// there, hence the free-form label — and the
/// `vm image pull --verify` ADR-0017 added). `delonix-scanner`'s admission
/// already did this properly (`TrustPolicyError::KeyUnreadable`), which is what
/// made the bare reads read as an oversight rather than a convention.
///
/// Shared from here, parameterised by the flag's own spelling, so the three
/// cannot drift — the rule `LogsArgs`/`KillArgs` follow for shared flags.
pub(crate) fn read_verify_key(flag: &str, key: &std::path::Path) -> Result<String> {
    std::fs::read_to_string(key).map_err(|e| {
        Error::Invalid(format!(
            "{flag} {}: cannot read the public key: {e}",
            key.display()
        ))
    })
}

#[cfg(test)]
pub(crate) fn assert_reads_as_a_noun(e: &Error) {
    let rendered = e.to_string();
    let noun = rendered
        .strip_prefix("no such ")
        .unwrap_or_else(|| panic!("not a NotFound rendering: {rendered}"));
    assert!(
        !noun.starts_with("no ") && !noun.starts_with("not "),
        "the payload repeats the Display's own words: {rendered}"
    );
    assert_eq!(
        super::exitcode::for_error(e),
        4,
        "a resource that does not exist exits 4: {rendered}"
    );
}

#[cfg(test)]
mod tests {
    /// The proxy comes from the environment, so the question is asked in a
    /// child process: this same test, with a proxy set where nothing listens.
    /// The plain client is the control — it must FAIL there, or the
    /// environment never reached the client and the test proves nothing.
    #[test]
    fn a_local_probe_does_not_go_through_the_proxy() {
        use std::io::{Read, Write};
        const URL: &str = "LOCAL_HTTP_TEST_URL";
        let get = |b: reqwest::blocking::ClientBuilder, url: &str| {
            b.timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap()
                .get(url)
                .send()
                .map(|r| r.status().as_u16())
        };
        if let Ok(url) = std::env::var(URL) {
            assert!(get(reqwest::blocking::Client::builder(), &url).is_err());
            assert_eq!(get(super::local_http(), &url).unwrap(), 204);
            return;
        }
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut c in server.incoming().flatten() {
                let _ = c.read(&mut [0u8; 1024]);
                let _ = c.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            }
        });
        let out = std::process::Command::new(delonix_node::own_exe().unwrap())
            .args([
                "--exact",
                "cmd::util::tests::a_local_probe_does_not_go_through_the_proxy",
            ])
            .env(URL, &url)
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("http_proxy", "http://127.0.0.1:9")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    /// #1072: the startup GC runs on the default root and on nothing else.
    #[test]
    fn the_startup_gc_runs_only_on_the_default_root() {
        let tmp = tempfile::tempdir().unwrap();
        let default = tmp.path().join("default");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&default).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&default, tmp.path().join("link")).unwrap();
        assert!(super::gc_applies_to(&default, &default));
        assert!(super::gc_applies_to(&tmp.path().join("link"), &default));
        assert!(!super::gc_applies_to(&other, &default));
    }

    use super::*;

    /// Each test gets its own store in a unique temp dir. Cargo runs these
    /// tests in parallel in one process, so a name built from the pid (and the
    /// clock) once let one test delete another's store mid-run; the returned
    /// guard removes the dir when the test ends, also on a failed assert.
    fn tmp_store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (Store::open(dir.path()).unwrap(), dir)
    }

    fn mk(id: &str, name: &str) -> Container {
        Container::new(
            id.to_string(),
            name.to_string(),
            "alpine".to_string(),
            vec!["sh".to_string()],
            "0".to_string(),
        )
    }

    fn mk_ns(id: &str, name: &str, ns: &str) -> Container {
        let mut c = mk(id, name);
        c.namespace = ns.to_string();
        c
    }

    #[test]
    fn a_name_in_two_namespaces_is_refused_not_guessed() {
        // Names are unique per (namespace, name), so two tenants may both own
        // `db`. Every destructive verb resolves through `find`, so picking one
        // would be picking a TENANT — `stop db` hitting the wrong team's
        // database. It refuses and names both instead.
        let (store, _dir) = tmp_store();
        store.save(&mk_ns("aaa1", "db", "teamA")).unwrap();
        store.save(&mk_ns("bbb2", "db", "teamB")).unwrap();

        let err = find(&store, "db").unwrap_err().to_string();
        assert!(err.contains("teamA/db"), "must name the candidates: {err}");
        assert!(err.contains("teamB/db"), "must name the candidates: {err}");

        // The qualified form resolves each, exactly.
        assert_eq!(find(&store, "teamA/db").unwrap().id, "aaa1");
        assert_eq!(find(&store, "teamB/db").unwrap().id, "bbb2");
        // ...and the id still works, as always.
        assert_eq!(find(&store, "bbb2").unwrap().name, "db");
        // A qualified name that does not exist is NotFound, not ambiguity.
        assert!(find(&store, "teamC/db").is_err_and(|e| e.is_not_found()));
    }

    #[test]
    fn a_unique_bare_name_still_resolves_exactly_as_before() {
        // Every node that does not use namespaces is this case; it must not
        // change at all.
        let (store, _dir) = tmp_store();
        store.save(&mk_ns("aaa1", "web", "default")).unwrap();
        store.save(&mk_ns("bbb2", "api", "teamA")).unwrap();
        assert_eq!(find(&store, "web").unwrap().id, "aaa1");
        assert_eq!(find(&store, "api").unwrap().id, "bbb2");
        assert!(find(&store, "nope").is_err_and(|e| e.is_not_found()));
    }

    #[test]
    fn find_ambiguous_prefix_is_an_error_not_the_newest() {
        // BUG regression guard: `find` used to silently return the FIRST
        // (newest-created) match on an ambiguous id prefix instead of
        // erroring — the exact opposite of Docker/Podman semantics.
        let (store, _dir) = tmp_store();
        store.save(&mk("a1f3000000000000", "old")).unwrap();
        store.save(&mk("a1f9000000000000", "new")).unwrap();
        let err = find(&store, "a1").unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("a1f300000000") || msg.contains("a1f900000000"),
            "{msg}"
        );
    }

    #[test]
    fn find_unique_prefix_resolves_normally() {
        let (store, _dir) = tmp_store();
        store.save(&mk("a1f3000000000000", "old")).unwrap();
        store.save(&mk("b2000000000000000", "other")).unwrap();
        let c = find(&store, "a1f3").unwrap();
        assert_eq!(c.name, "old");
    }

    #[test]
    fn find_exact_name_wins_even_with_ambiguous_id_prefix() {
        // An exact id/name match is unambiguous by definition and must win
        // outright, even if OTHER containers' ids happen to share a prefix
        // with the query string.
        let (store, _dir) = tmp_store();
        store.save(&mk("a1f3000000000000", "web")).unwrap();
        store.save(&mk("a1f9000000000000", "other")).unwrap();
        let c = find(&store, "web").unwrap();
        assert_eq!(c.id, "a1f3000000000000");
    }
}
