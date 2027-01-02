//! `delonix build` — builds an image from a Dockerfile.
//!
//! Each stage's tree is kept one of two ways, by the engine's mode:
//!
//! - **Rootless** (ADR-0122, phase 2, in [`layers`]): a stack of read-only
//!   directories, the base image's extracted layers and one directory per
//!   step. A step that changes the tree runs on an overlay of that stack, and
//!   the overlay's upper, which holds only what the step wrote, becomes the
//!   next directory of the stack. A `RUN` runs in a work container of its own
//!   (placeholder `sleep infinity`, entered with `runtime::exec`) whose init
//!   mounts that overlay, as any rootless container's is; a `COPY` runs in a
//!   child that mounts it in a mount namespace of its own (`__ovlrun`). The
//!   packaging tars the whole stack, seen through one more overlay, into the
//!   image's one squashed layer (`ImageStore::commit_flat_rootfs_from_tar`).
//! - **Root**: one overlay the engine mounts on the host for the stage, written
//!   in place by every step, run by one work container, and packaged from its
//!   upper (`commit_upper` + `build_image`).
//!
//! **Multi-stage** (`FROM ... AS <name>` + `COPY --from=<stage>`): each stage
//! (including the final one) is built the same way, and an intermediate
//! stage's tree is kept until the WHOLE build finishes, so a later stage's
//! `COPY --from=<name-or-index>` can read out of it ([`copy_into_rootfs`]
//! takes an arbitrary "source root", not just the build context). Rootless,
//! `FROM <earlier-stage>` starts from the same stack, and nothing is copied;
//! in root mode the stage's tree is cloned with `cp -a --reflink=auto`. The
//! one gap: committing the FINAL image in **root** mode needs a real OCI base
//! `Image` for lineage, so a final stage whose `FROM` names an earlier stage
//! errors out early there; rootless has no such restriction (it packs a flat
//! squash layer, no lineage to carry).
//!
//! **Layer cache** (`<root>/build-cache/<hash>/diff`, `--no-cache` to bypass,
//! **rootless only**): a rolling hash chain, one link per instruction (`RUN`
//! and `COPY` leave a layer; `ENV`, `USER` and `WORKDIR` fold into the chain
//! without one, since they do not touch the tree but DO affect later `RUN`s).
//! Before a `RUN`/`COPY` executes, its link's hash is checked against the
//! cache; on a hit the step is skipped and its entry is put on the stack. A
//! step that runs has its upper renamed into the cache. `COPY`'s link hashes
//! the actual bytes being copied, not just the src/dst strings, so a changed
//! file invalidates the cache from that point on — the "everything after the
//! first change re-runs" semantics of classic Docker caching. **Root mode
//! never caches** (always executes for real): its one overlay per stage has
//! no layer per step to reuse. Entries no build has used in a week go with
//! `system prune` (`builder prune` and `--build-cache` take them sooner).
//!
//! **`RUN --mount=type=cache,target=<path>[,id=<name>]`** (M03 of the 13-
//! improvements programme, next to `type=secret` above): a PERSISTENT,
//! read-write directory (`<root>/build-cache/mounts/<sha256(id)>`, `id`
//! defaults to `target` — Docker's own rule) bind-mounted for the duration
//! of one `RUN` and kept across builds and across Dockerfiles — a package
//! manager's download cache is the canonical use. Same mechanism as a
//! secret mount (`runtime::mount_live`, invisible to the layer cache/final
//! image because it only exists in the container's own mount namespace),
//! but writable and never torn down between builds. A cache HIT on the
//! instruction-hash chain skips the `RUN` entirely, so it never touches the
//! cache mount's directory either — only a miss does. `sharing=`/`ro`
//! (Docker's own extra fields) are refused rather than silently accepted-
//! and-ignored: there is no cross-process locking between concurrent
//! `delonix build`s sharing a cache id yet, and every cache mount is
//! read-write. No GC/TTL here either, same honestly-stated gap as the
//! layer cache above.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use clap::Args;
use delonix_compute::Container;
use delonix_linux as runtime;
use delonix_model::{Error, Result};
use delonix_node::generate_id;
use delonix_oci::build::{parse_dockerfile_with_args, substitute_vars, RunStep, Step};
use delonix_oci::dockerignore::DockerIgnore;
use delonix_oci::{Image, ImageStore};
use delonix_state::Store;
use sha2::{Digest, Sha256};

use super::util::{open_stores, prepare_rootfs_flat, resolve_or_pull_platform};

pub(crate) mod layers;
use layers::Layers;

#[derive(Args)]
pub struct BuildArgs {
    /// Build context (default: `.`) — root for `COPY`. `-` reads the Dockerfile from stdin.
    #[arg(value_hint = clap::ValueHint::DirPath, default_value = ".")]
    context: PathBuf,
    /// Path of the Dockerfile (default: `<context>/Dockerfile`). `-` reads it from stdin.
    #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
    file: Option<PathBuf>,
    /// Tag of the resulting image (`repo:tag`), repeatable. Without one the image
    /// has only its id.
    #[arg(short = 't', long = "tag")]
    tag: Vec<String>,
    /// Build-time variable (`KEY=VALUE`), repeatable — only takes effect for a
    /// name the Dockerfile actually declares with `ARG KEY[=default]` (an
    /// override with no matching `ARG` is reported and ignored, same as Docker).
    #[arg(long = "build-arg")]
    build_arg: Vec<String>,
    /// Bypasses the layer cache entirely (neither reads nor writes it) — same
    /// as Docker's `--no-cache`.
    #[arg(long = "no-cache")]
    no_cache: bool,
    /// `id=<name>,src=<path>` — a secret a `RUN --mount=type=secret,id=<name>`
    /// can bind-mount for the duration of that one instruction (never baked
    /// into a layer). Repeatable.
    #[arg(long = "secret")]
    secret: Vec<String>,
    /// `linux/<arch>` (e.g. `linux/arm64`) — cross-arch build. Resolves the
    /// correct-arch base image and stamps it into the result; actually running
    /// a foreign-arch `RUN` needs the host's own binfmt_misc/qemu-user-static
    /// already registered (not managed by delonix — a clear preflight error
    /// names the missing interpreter instead of a confusing mid-build failure).
    #[arg(long = "platform")]
    platform: Option<String>,
    /// Name or index of a `FROM ... AS <name>` stage to stop the build at and
    /// package as the result, instead of the Dockerfile's own final stage.
    /// Only the stages the target itself needs (everything at or before it,
    /// in file order) are built — later stages are skipped entirely.
    #[arg(long = "target")]
    target: Option<String>,
    /// The network every `RUN` gets, as `docker build --network`: `default`
    /// (a network namespace of its own with NAT to the outside, as `run` gives,
    /// so a `RUN` fetches packages but cannot reach the host's loopback), `host`
    /// (the host's network, loopback included — only when asked for) or `none`
    /// (only loopback).
    #[arg(long = "network", value_parser = ["default", "host", "none"], default_value = "default")]
    network: String,
    /// Emit SLSA v1 provenance for this build, cached next to the image (attach
    /// it to a registry later with `image provenance <ref> --attach`).
    /// `--provenance` or `--provenance=max` records build-arg values;
    /// `--provenance=min` withholds them (safe on any build). Off by default.
    #[arg(long = "provenance", value_name = "mode", num_args = 0..=1, default_missing_value = "max")]
    provenance: Option<String>,
}

/// Parses `KEY=VALUE` build-arg flags into pairs, dropping anything malformed
/// (missing `=`) with a warning rather than failing the whole build over a typo.
pub(crate) fn parse_build_args(raw: &[String]) -> Vec<(String, String)> {
    raw.iter()
        .filter_map(|kv| match kv.split_once('=') {
            Some((k, v)) => Some((k.to_string(), v.to_string())),
            None => {
                eprintln!(
                    "{}",
                    super::po::tf(
                        "warning: --build-arg '{kv}' ignored — expected KEY=VALUE",
                        &[("kv", kv)],
                    )
                );
                None
            }
        })
        .collect()
}

/// Same character class as `delonix_state::secret`'s own secret-name
/// validation — kept local rather than shared for a 1-line check, matching
/// this file's own `safe_join`/`confine_to` precedent of small, self-contained
/// security helpers next to their one use.
fn valid_secret_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// Parses `--secret id=<name>,src=<path>` flags (repeatable) into an id→path
/// map. Unlike `--build-arg`, a malformed entry is a **hard error** — a
/// `RUN --mount=type=secret,id=x,required=true` silently missing its source
/// would surface as a confusing missing-file error deep inside the build
/// instead of an actionable one up front.
pub(crate) fn parse_build_secrets(raw: &[String]) -> Result<HashMap<String, PathBuf>> {
    let mut out = HashMap::new();
    for entry in raw {
        let mut id = None;
        let mut src = None;
        for pair in entry.split(',') {
            match pair.split_once('=') {
                Some(("id", v)) => id = Some(v),
                Some(("src", v)) => src = Some(v),
                _ => {
                    return Err(Error::Invalid(super::po::tf(
                        "--secret '{entry}': expects 'id=<name>,src=<path>'",
                        &[("entry", entry)],
                    )))
                }
            }
        }
        let id = id.ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "--secret '{entry}': missing 'id=<name>'",
                &[("entry", entry)],
            ))
        })?;
        let src = src.ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "--secret '{entry}': missing 'src=<path>'",
                &[("entry", entry)],
            ))
        })?;
        if !valid_secret_id(id) {
            return Err(Error::Invalid(super::po::tf(
                "--secret id='{id}': only letters/digits/'_'/'-'/'.' are accepted",
                &[("id", id)],
            )));
        }
        let path = PathBuf::from(src);
        if !path.is_file() {
            return Err(Error::Invalid(super::po::tf(
                "--secret id='{id}': '{src}' is not an existing file",
                &[("id", id), ("src", src)],
            )));
        }
        out.insert(id.to_string(), path);
    }
    Ok(out)
}

/// Parses `--platform linux/<arch>` into the OCI arch token (`amd64`, `arm64`,
/// ...) — this engine is Linux-only, so any `os` other than `linux` is a clear
/// error rather than a silently-ignored flag.
pub(crate) fn parse_platform(s: &str) -> Result<String> {
    let (os, arch) = s.split_once('/').ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "--platform '{s}': expects 'linux/<arch>' (e.g.: linux/arm64)",
            &[("s", s)],
        ))
    })?;
    if os != "linux" {
        return Err(Error::Invalid(super::po::tf(
            "--platform '{s}': only 'linux/<arch>' is supported (this engine does not run another OS)",
            &[("s", s)],
        )));
    }
    if arch.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "--platform '{s}': empty arch",
            &[("s", s)],
        )));
    }
    Ok(arch.to_string())
}

/// Resolves the default build file: `Delonixfile` if it exists in the
/// context, otherwise `Dockerfile` (same grammar — `parse_dockerfile` already
/// supports the Delonix extensions `SCAN`/`CPUS`/`MEMORY`/`SECURITY`/
/// `HEALTHCHECK` regardless of the file name; `Delonixfile` is just the
/// canonical name, discovered by default, for those who do not want to reuse
/// the `Dockerfile` name).
pub(crate) fn default_build_file(context: &Path) -> PathBuf {
    let delonixfile = context.join("Delonixfile");
    if delonixfile.exists() {
        delonixfile
    } else {
        context.join("Dockerfile")
    }
}

pub fn run(args: BuildArgs) -> Result<()> {
    for tag in &args.tag {
        delonix_oci::image::check_reference(tag)?;
    }
    let dash = Path::new("-");
    let from_stdin = args.context == dash || args.file.as_deref() == Some(dash);
    // Held to the end: an empty context, and the Dockerfile that came on stdin.
    let tmp = tempfile::tempdir()?;
    let context = if args.context == dash {
        tmp.path().join("context")
    } else {
        args.context.clone()
    };
    let file = if from_stdin {
        let text = std::io::read_to_string(std::io::stdin())?;
        std::fs::create_dir_all(tmp.path().join("context"))?;
        let path = tmp.path().join("Dockerfile");
        std::fs::write(&path, text)?;
        path
    } else {
        args.file
            .clone()
            .unwrap_or_else(|| default_build_file(&context))
    };
    let tag = args.tag.first().map_or("", String::as_str);
    let build_args = parse_build_args(&args.build_arg);
    let secrets = parse_build_secrets(&args.secret)?;
    let platform = args.platform.as_deref().map(parse_platform).transpose()?;
    let img = build_from_spec(
        &context,
        &file,
        tag,
        &build_args,
        !args.no_cache,
        &secrets,
        platform.as_deref(),
        args.target.as_deref(),
        BuildNet::parse(&args.network),
    )?;
    if args.tag.len() > 1 {
        let (images, _) = open_stores()?;
        for more in &args.tag[1..] {
            images.tag(&img.id, more)?;
        }
    }
    if let Some(mode_raw) = &args.provenance {
        let mode = match mode_raw.as_str() {
            "min" => delonix_scanner::ProvenanceMode::Min,
            "max" | "" => delonix_scanner::ProvenanceMode::Max,
            other => {
                return Err(Error::Invalid(super::po::tf(
                    "--provenance '{mode}': expected 'min' or 'max'",
                    &[("mode", other)],
                )))
            }
        };
        write_provenance(mode, &img, &file, tag, platform.as_deref(), &build_args)?;
    }
    println!("{}", img.short_id());
    Ok(())
}

/// Caches the SLSA provenance for a just-built image at
/// `<root>/images/<id>.provenance.json`, the read side of `image provenance`.
/// Re-reads+parses the Dockerfile (cheap) to recover the base-image `FROM`
/// references and resolves each in the local store — those that resolve are the
/// build's `resolvedDependencies` (a `FROM <stage>` alias does not resolve and
/// is correctly skipped). The built image is the statement's subject; the clock
/// is the image's own commit instant.
fn write_provenance(
    mode: delonix_scanner::ProvenanceMode,
    img: &Image,
    dockerfile: &Path,
    tag: &str,
    platform: Option<&str>,
    build_args: &[(String, String)],
) -> Result<()> {
    let (images, _store) = open_stores()?;
    let text = std::fs::read_to_string(dockerfile).unwrap_or_default();
    let materials = match delonix_oci::build::parse_dockerfile_with_args(&text, build_args) {
        Ok(df) => std::iter::once(df.from.clone())
            .chain(df.stages.iter().map(|s| s.from.clone()))
            .filter_map(|r| {
                images
                    .resolve(&r)
                    .ok()
                    .map(|base| delonix_scanner::Material {
                        uri: r.clone(),
                        sha256: Some(base.id.trim_start_matches("sha256:").to_string()),
                    })
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let facts = delonix_scanner::ProvenanceFacts {
        builder_id: format!(
            "https://github.com/ngolacloud/delonix@{}",
            env!("CARGO_PKG_VERSION")
        ),
        build_type: "https://github.com/ngolacloud/delonix/build@v1".to_string(),
        target: tag.to_string(),
        dockerfile: dockerfile.display().to_string(),
        platform: platform
            .unwrap_or_else(|| delonix_oci::build::oci_arch())
            .to_string(),
        build_args: build_args.to_vec(),
        materials,
        invocation_id: img.id.clone(),
        finished_on: Some(format!(
            "{}Z",
            super::container::unix_secs_to_rfc3339_prefix(img.created_unix)
        )),
    };
    let predicate = delonix_scanner::slsa_provenance_predicate(&facts, mode);
    let path = super::scan::provenance_path(images.root(), &img.id);
    std::fs::write(&path, serde_json::to_vec_pretty(&predicate)?)?;
    Ok(())
}

/// The accumulated state of one finished stage — what a LATER stage needs from
/// an EARLIER one, whether referencing it via `FROM <stage>` (built on its
/// tree) or `COPY --from=<stage>` (a read of its tree, untouched).
#[derive(Clone)]
struct StageResult {
    /// The container id of the stage's last work container — may have changed
    /// several times over the stage's steps (each cache hit retires the work
    /// container, and the next one gets a fresh id; see `build_one_stage`).
    /// Needed by the caller to know which id to pass to `commit_upper` /
    /// `reexec_mapped` for the FINAL stage, since it can no longer just assume
    /// "the last container ever created".
    id: String,
    /// The stage's tree.
    fs: StageFs,
    cmd: Vec<String>,
    entrypoint: Vec<String>,
    env: Vec<String>,
    workdir: String,
    user: String,
    /// The layer-cache hash chain's current link — the "base identity" a
    /// LATER stage's own chain builds on, whether via `COPY --from` (doesn't
    /// change the chain) or `FROM <this-stage>` (starts the new stage's chain
    /// here). A real image's chain starts at its content-addressed `id`
    /// (stable across builds); a cloned stage's chain starts at whatever the
    /// source stage's chain had ended at.
    chain_hash: String,
    /// `Some` only when this stage's `FROM` resolved to a real pulled image —
    /// needed for the root-mode OCI commit if this ends up being the FINAL
    /// stage's base (lineage/diff_ids come from a real `Image`, not a clone).
    image: Option<Image>,
}

/// Where a stage's tree is, by the engine's mode (see the module comment).
#[derive(Clone)]
enum StageFs {
    /// Root mode: the overlay the engine mounted on the host for the stage,
    /// written in place by every step.
    Mounted(String),
    /// Rootless: the stack the next step runs on.
    Layered(Layers),
}

/// Resolves a stage's `FROM <token>`: either an EARLIER stage's name/index
/// (Docker's "build on top of another stage" form) or a real image reference
/// (pull/resolve as usual).
///
/// Rootless, an image's stack gets the image's owners as a layer of their own
/// (`layers::add_owners`), whose directory, when it is not a cache entry, is
/// recorded in `ids` for the cleanup.
fn resolve_stage_base(
    images: &ImageStore,
    from: &str,
    stages: &HashMap<String, StageResult>,
    new_id: &str,
    platform: Option<&str>,
    use_cache: bool,
    ids: &mut Vec<String>,
) -> Result<StageResult> {
    if let Some(prior) = stages.get(from) {
        let fs = match &prior.fs {
            StageFs::Mounted(rootfs) => StageFs::Mounted(clone_rootfs(images, rootfs, new_id)?),
            StageFs::Layered(stack) => StageFs::Layered(stack.clone()),
        };
        Ok(StageResult {
            id: new_id.to_string(),
            fs,
            cmd: prior.cmd.clone(),
            entrypoint: prior.entrypoint.clone(),
            env: prior.env.clone(),
            workdir: prior.workdir.clone(),
            user: prior.user.clone(),
            chain_hash: prior.chain_hash.clone(),
            image: None,
        })
    } else if from == "scratch" {
        // `FROM scratch` (Docker): the EMPTY base, not an image to pull. Without
        // this it fell through to `resolve_or_pull`, which has no local
        // `scratch` and went to the registry for `library/scratch` — DX-4401.
        // `Image::scratch` has no layers, so `export_rootfs` lays down an empty
        // tree the `COPY`/`RUN` steps then fill.
        let img = Image::scratch();
        let fs = if runtime::is_rootless() {
            StageFs::Layered(Layers::default())
        } else {
            StageFs::Mounted(prepare_rootfs_flat(images, &img, new_id)?)
        };
        Ok(StageResult {
            id: new_id.to_string(),
            fs,
            cmd: img.config.cmd.clone(),
            entrypoint: img.config.entrypoint.clone(),
            env: img.config.env.clone(),
            workdir: "/".to_string(),
            user: img.config.user.clone(),
            chain_hash: img.id.clone(),
            image: Some(img),
        })
    } else {
        let img = resolve_or_pull_platform(images, from, platform)?;
        let fs = if runtime::is_rootless() {
            let mut stack = Layers::of_image(images, &img)?;
            layers::add_owners(images, &img, &mut stack, use_cache, ids);
            StageFs::Layered(stack)
        } else {
            let rootfs = prepare_rootfs_flat(images, &img, new_id)?;
            apply_base_owners(images, &img, &rootfs);
            StageFs::Mounted(rootfs)
        };
        let workdir = if img.config.working_dir.is_empty() {
            "/".to_string()
        } else {
            img.config.working_dir.clone()
        };
        Ok(StageResult {
            id: new_id.to_string(),
            fs,
            cmd: img.config.cmd.clone(),
            entrypoint: img.config.entrypoint.clone(),
            env: img.config.env.clone(),
            workdir,
            user: img.config.user.clone(),
            chain_hash: img.id.clone(),
            image: Some(img),
        })
    }
}

/// Clones an EARLIER stage's rootfs into a NEW stage's rootfs directory —
/// `FROM <stage>`, not `FROM <image>`. `cp -a --reflink=auto` (copy-on-write
/// where the filesystem supports it, e.g. btrfs/xfs) preserves symlinks,
/// permissions and xattrs verbatim; a rootfs is full of symlinks
/// (`/bin -> usr/bin`, …) that a naive recursive copy would wrongly dereference.
fn clone_rootfs(images: &ImageStore, src_rootfs: &str, id: &str) -> Result<String> {
    let dst = images.root().join("containers").join(id).join("rootfs");
    if !copy_tree(Path::new(src_rootfs), &dst) {
        return Err(Error::Invalid(super::po::tf(
            "cp of stage '{src}' failed",
            &[("src", src_rootfs)],
        )));
    }
    Ok(dst.to_string_lossy().into_owned())
}

/// Copies a rootfs tree with its owners, modes and links: inside the mapped
/// user namespace when there is one (see `mapped::cptree` for why a plain
/// `cp -a` lost the owners a `RUN chown` had written), directly otherwise.
pub(crate) fn copy_tree(src: &Path, dst: &Path) -> bool {
    let (s, d) = (src.to_string_lossy(), dst.to_string_lossy());
    match runtime::reexec_mapped(&["__cptree", &s, &d]) {
        Some(ok) => ok,
        None => super::mapped::cptree(src, dst).is_ok(),
    }
}

/// Gives a freshly exported base rootfs the owners its image records, so a
/// `RUN` that executes as the image's user finds its own directories its own.
/// Best-effort: without it the build behaves as it did before (ADR-0062).
fn apply_base_owners(images: &ImageStore, img: &Image, rootfs: &str) {
    let Ok(owners) = images.image_owners(img) else {
        return;
    };
    if owners.is_empty() {
        return;
    }
    let index = Path::new(rootfs).with_file_name("base-owners");
    if std::fs::write(&index, delonix_compute::owners::encode(&owners)).is_err() {
        return;
    }
    let (r, i) = (rootfs.to_string(), index.to_string_lossy().into_owned());
    if runtime::reexec_mapped(&["__chownidx", &r, &i]).is_none() && !runtime::is_rootless() {
        let _ = super::mapped::chownidx(Path::new(rootfs), &index);
    }
    let _ = std::fs::remove_file(&index);
}

/// The uid/gid a `RUN` executes as, or `None` for root.
///
/// `user` is the `USER` in effect, resolved against the rootfs as it is NOW —
/// an earlier `RUN adduser app` is what makes `USER app` resolvable. A host
/// that cannot hold a second uid (rootless with no subordinate range) runs the
/// step as root, as it always did.
fn run_as(rootfs: &str, user: &str) -> Result<Option<(u32, Option<u32>)>> {
    if !delonix_compute::run::image_user_is_non_root(user) || !runtime::can_map_id_range() {
        return Ok(None);
    }
    let ids = delonix_oci::rootfs_user::resolve_user(Path::new(rootfs), user).map_err(|e| {
        use delonix_oci::rootfs_user::UserLookupError as E;
        let why = match e {
            E::EmptyUser => "the user is empty".to_string(),
            E::NoSuchUser(u) => format!("no user '{u}' in the image at this step"),
            E::NoSuchGroup(g) => format!("no group '{g}' in the image at this step"),
        };
        Error::Invalid(format!("USER {user}: {why}"))
    })?;
    Ok((ids.0 != 0).then_some(ids))
}

/// Title of an instruction on the progress line — the instruction AS WRITTEN
/// in the file, shortened.
///
/// Rebuilding the line instead of storing it is deliberate: the `Step` has
/// already lost the original spelling (an `ENV K V` and an `ENV K=V` arrive here
/// identical), and what the reader needs is to recognize WHICH of their
/// instructions is running, not a faithful quote. A long `RUN` is truncated
/// because the line has to fit next to the time and the icon; the cut is by
/// CHARACTERS, not bytes — a `COPY` with accents in the path would panic slicing
/// by byte index, the same trap the audit already found in the HTTP response
/// summary.
fn step_title(step: &Step) -> Option<String> {
    const MAX: usize = 60;
    let raw = match step {
        Step::Run(r) => format!("RUN {}", r.cmdline),
        // As written, flags included: `--chmod`/`--chown` change what the
        // instruction DOES, so a progress line that hid them would stop
        // identifying which of two otherwise-identical COPYs is running.
        Step::Copy {
            src,
            dst,
            from,
            chmod,
            chown,
        } => {
            let mut f = String::from("COPY");
            if let Some(stage) = from {
                f.push_str(&format!(" --from={stage}"));
            }
            if let Some(m) = chmod {
                f.push_str(&format!(" --chmod={m:o}"));
            }
            if let Some(o) = chown {
                f.push_str(&format!(" --chown={o}"));
            }
            format!("{f} {src} {dst}")
        }
        // `ENV`/`WORKDIR` don't touch the rootfs — they change in-memory state
        // and return instantly. A step for them would be a flash of chrome over
        // work nobody waited on, the same argument that led `step_after` to
        // exist.
        Step::Env { .. } | Step::Workdir(_) | Step::User(_) => return None,
    };
    // A `RUN` continued over several lines arrives with the indentation of each
    // continuation inside it (`--quiet      && { cargo …`). One space per gap
    // is what the reader typed, as far as the line can show.
    let raw = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = raw.chars().take(MAX).collect();
    if raw.chars().count() > MAX {
        out.push('…');
    }
    Some(out)
}

/// The label a stage's progress line starts with: its `AS` name, or the image
/// it starts `FROM` without the registry path (`cc-debian12:nonroot`), cut so
/// the counter and the instruction still fit on the line.
fn stage_label(name: Option<&str>, from: &str) -> String {
    const MAX: usize = 28;
    let raw = name.unwrap_or_else(|| from.rsplit('/').next().unwrap_or(from));
    let mut out: String = raw.chars().take(MAX).collect();
    if raw.chars().count() > MAX {
        out.push('…');
    }
    out
}

/// How a build draws its instructions.
///
/// **On a live terminal** (a TTY, without `DELONIX_VERBOSE`) one STAGE is one
/// line. It opens before the base image is prepared and is renamed as each
/// instruction starts (`build [3/6] RUN cargo build…`). It closes once, with
/// the stage's total time. The `RUN` output goes into the fold (see
/// [`RunFold`]) and is shown only under a step that failed.
///
/// What it replaced: a plan of `○` lines up front, then a `•` and a `✓` line
/// per instruction, with the `RUN` output streaming between them: three lines
/// per instruction, the same list printed twice.
///
/// **Off a TTY, or verbose** (CI logs, pipes, `2>&1` files), each instruction
/// still opens and closes its own line and the output streams. A log is read
/// afterwards, and cursor tricks are garbage there.
struct StepView<'a> {
    p: &'a mut super::output::Progress,
    live: bool,
    label: String,
    total: usize,
    done: usize,
}

impl<'a> StepView<'a> {
    fn new(p: &'a mut super::output::Progress, label: String, steps: &[Step]) -> Self {
        let live = p.live();
        let total = steps.iter().filter_map(step_title).count();
        Self {
            p,
            live,
            label,
            total,
            done: 0,
        }
    }

    fn title(&self, k: usize, what: &str) -> String {
        format!("{} [{k}/{}] {what}", self.label, self.total)
    }

    /// Opens the stage's line BEFORE its base rootfs is prepared: copying a
    /// large base image is seconds of work that used to draw nothing.
    fn open(&mut self, from: &str) {
        if self.live {
            let t = self.title(0, &format!("FROM {from}"));
            self.p.step(&t, "");
        }
    }

    /// An instruction starts.
    fn begin(&mut self, what: &str) {
        if self.live {
            self.done += 1;
            let t = self.title(self.done, what);
            self.p.retitle(&t);
        } else {
            self.p.step(what, "");
        }
    }

    /// An instruction ended well (run or served from the cache).
    fn end(&mut self) {
        if !self.live {
            self.p.ok();
        }
    }

    /// The stage ended well: its single line closes with the total.
    fn finish(&mut self) {
        if self.live {
            let t = super::po::tf(
                "{stage} ({n} step(s))",
                &[("stage", &self.label), ("n", &self.total.to_string())],
            );
            self.p.retitle(&t);
            self.p.ok();
        }
    }
}

/// A `RUN`'s stdout and stderr, read from a pipe into the progress fold.
///
/// The exec writes into the pipe (`ExecOverrides::output_fd`). A thread reads
/// it line by line and hands each line to `capture_line`, which keeps the tail
/// for the step's `✗`. A line nobody is collecting is printed, so output is
/// never lost silently.
struct RunFold {
    write: std::os::fd::OwnedFd,
    reader: std::thread::JoinHandle<()>,
}

impl RunFold {
    fn open() -> Option<Self> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let (read, write) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).ok()?;
        // SAFETY: both fds were just returned by `pipe2` and nothing else owns
        // them; each `OwnedFd` closes its own exactly once.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(read), OwnedFd::from_raw_fd(write)) };
        let reader = std::thread::spawn(move || {
            use std::io::BufRead;
            let r = std::io::BufReader::new(std::fs::File::from(read));
            for line in r.split(b'\n') {
                let Ok(line) = line else { break };
                let text = String::from_utf8_lossy(&line);
                // A progress bar redraws with `\r`: its last frame is the line.
                let text = text.rsplit('\r').find(|t| !t.is_empty()).unwrap_or("");
                if !super::output::capture_line(text) {
                    eprintln!("{text}");
                }
            }
        });
        Some(Self { write, reader })
    }

    fn fd(&self) -> i32 {
        use std::os::fd::AsRawFd;
        self.write.as_raw_fd()
    }

    /// Closes our end and waits for the reader to drain the rest. Call it only
    /// once the `RUN`'s processes are gone (`end_step_processes`): a leftover
    /// process holding the pipe would keep the reader waiting.
    fn close(self) {
        drop(self.write);
        let _ = self.reader.join();
    }
}

/// Builds ONE stage end to end: resolves its base (image or earlier stage),
/// runs its steps, and returns EVERY id (directory under `<root>/containers`)
/// allocated along the way, for the caller to clean up, with the resulting
/// state. Removes nothing itself: an intermediate stage's tree must survive
/// until every later stage that might `COPY --from`/`FROM` it has run.
///
/// **Why "ids", plural**: rootless, every step that changes the tree gets a
/// directory of its own for its overlay, and a `RUN` a work container under the
/// same id. Without the cache, a step's upper stays in that directory as a
/// layer of the stack until the build ends; with it, the upper moves into the
/// cache and the directory is left with only the overlay's scratch. Some ids
/// never get a container (a `COPY`'s, the view a `COPY --from` reads through),
/// so they have no `Store` record and can be cleaned up only by id.
#[allow(clippy::too_many_arguments)]
fn build_one_stage(
    store: &Store,
    images: &ImageStore,
    context: &Path,
    from: &str,
    steps: &[Step],
    stages: &HashMap<String, StageResult>,
    use_cache: bool,
    secrets: &HashMap<String, PathBuf>,
    platform: Option<&str>,
    net: BuildNet,
    label: String,
    p: &mut super::output::Progress,
) -> (Vec<String>, Result<StageResult>) {
    let mut view = StepView::new(p, label, steps);
    let mut all_ids: Vec<String> = Vec::new();
    let rootless = runtime::is_rootless();
    // Cache is ROOTLESS-ONLY: a hit stacks a step's layer (ADR-0122), and root
    // mode keeps one overlay per stage, written in place, with no layer per
    // step to stack (see the module comment).
    let use_cache = use_cache && rootless;
    // What `COPY` from the context never sees, read once per stage. Only the
    // context is filtered: a `COPY --from=<stage>` reads an image's rootfs,
    // which no `.dockerignore` describes.
    let ignore = DockerIgnore::load(context);
    let id = generate_id();
    all_ids.push(id.clone());
    // A pull draws its own per-layer lines, and they must not run under the
    // stage's live line, so an image that is not local yet is pulled first.
    // `resolve_stage_base` then finds it in the store.
    if view.live && from != "scratch" && !stages.contains_key(from) {
        if let Err(e) = resolve_or_pull_platform(images, from, platform) {
            return (all_ids, Err(e));
        }
    }
    view.open(from);
    let mut base =
        match resolve_stage_base(images, from, stages, &id, platform, use_cache, &mut all_ids) {
            Ok(b) => b,
            Err(e) => return (all_ids, Err(e)),
        };

    // `COPY --from=<image>` (#1080): a `--from` that names no stage built before
    // this point is an image reference — Docker, BuildKit and Podman pull it and
    // copy from its rootfs, which is how tools pinned by digest are brought in
    // (`COPY --from=ghcr.io/astral-sh/uv:… /uv /bin/`). Resolved once per
    // reference with the same pull and digest checks as `FROM`, into a flat
    // rootfs of its own whose id joins `all_ids`, so the caller's cleanup removes
    // it like any work container. Kept OUT of `stages`: a later `FROM` of the
    // same reference must still pull the real image, not clone this copy. A bare
    // number is a stage index, never an image.
    let mut image_sources: HashMap<String, StageResult> = HashMap::new();
    for step in steps {
        let Step::Copy { from: Some(r), .. } = step else {
            continue;
        };
        if stages.contains_key(r)
            || image_sources.contains_key(r)
            || r.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let src_id = generate_id();
        all_ids.push(src_id.clone());
        match resolve_stage_base(
            images,
            r,
            &HashMap::new(),
            &src_id,
            platform,
            use_cache,
            &mut all_ids,
        ) {
            Ok(src) => {
                image_sources.insert(r.clone(), src);
            }
            Err(e) => {
                return (
                    all_ids,
                    Err(Error::Invalid(format!(
                        "{}: {e}",
                        super::po::tf(
                            "COPY --from={stage_ref}: not a stage defined before this point, and not an image that resolves",
                            &[("stage_ref", r)],
                        )
                    ))),
                )
            }
        }
    }

    // Root mode: the stage's one tree and its one work container, under `id`.
    // Rootless: the stack, which every step that changes the tree grows.
    let cur_id = id;
    let mut fs = base.fs.clone();
    let mut container: Option<Container> = None;
    let mut cur_env = base.env.clone();
    let mut cur_workdir = base.workdir.clone();
    // The user a `RUN` executes as: the base image's, until a `USER` changes it.
    let mut cur_user = base.user.clone();
    let mut chain_hash = hash_link(&base.chain_hash, layers::CACHE_FORMAT);
    // A `RUN` without network can end differently from the same `RUN` with it
    // (#1083), and one on the host's network can read what only the host's
    // loopback serves, so a layer cached by one mode is never reused by another.
    // `default` adds nothing: the layers cached before it existed came from
    // `host`, the old default, and are reused as they were.
    match net {
        BuildNet::None => chain_hash = hash_link(&chain_hash, "NETWORK:none"),
        BuildNet::Host => chain_hash = hash_link(&chain_hash, "NETWORK:host"),
        BuildNet::Default => {}
    }

    let result = (|| -> Result<()> {
        for step in steps {
            // Only an instruction that TOUCHES the rootfs is announced: on a live
            // terminal it renames the stage's line, elsewhere it opens its own
            // (see `StepView`).
            if let Some(t) = step_title(step) {
                view.begin(&t);
            }
            match step {
                Step::Env { key, val } => {
                    // `ENV PATH=/app/.venv/bin:$PATH` is one of the most common
                    // Dockerfile idioms there is — the `$PATH` refers to whatever
                    // is ALREADY in `cur_env` (the base image's own env, or an
                    // earlier `ENV` in this same file), not a literal string to
                    // carry forward verbatim. Expanding HERE (not left to the
                    // exec shell) matters because `sh_export` deliberately
                    // single-quotes every value it emits (anti-injection) — a
                    // `$PATH` inside single quotes never expands there, so
                    // without this the value landed in the container byte for
                    // byte. Measured live: the `python` template's own `ENV
                    // PATH=/app/.venv/bin:$PATH` dropped `/usr/local/bin` from
                    // PATH entirely, and `RUN pip install` failed with "pip:
                    // not found" on an image where pip was sitting right there.
                    let val = expand_env_value(&cur_env, val)?;
                    let prefix = format!("{key}=");
                    cur_env.retain(|kv| !kv.starts_with(&prefix));
                    cur_env.push(format!("{key}={val}"));
                    // Doesn't touch the rootfs, but DOES affect every RUN from
                    // here on — must still shift the chain, or two Dockerfiles
                    // differing only in an ENV value would collide on the same
                    // cache key for their next RUN. Hashes the EXPANDED value:
                    // it is what actually changed the environment.
                    chain_hash = hash_link(&chain_hash, &format!("ENV:{key}={val}"));
                }
                Step::User(user) => {
                    cur_user = user.clone();
                    // Like ENV: no change to the rootfs, but every later RUN
                    // runs differently, so the cache chain has to move.
                    chain_hash = hash_link(&chain_hash, &format!("USER:{cur_user}"));
                }
                Step::Workdir(dir) => {
                    cur_workdir = if dir.starts_with('/') {
                        dir.clone()
                    } else {
                        format!("{cur_workdir}/{dir}")
                    };
                    chain_hash = hash_link(&chain_hash, &format!("WORKDIR:{cur_workdir}"));
                }
                Step::Copy {
                    src,
                    dst,
                    from: copy_from,
                    chmod,
                    chown,
                } => {
                    let (source, stage_rel) =
                        resolve_copy_source(context, stages, &image_sources, src, copy_from)?;
                    let filter = copy_from.is_none().then_some(&ignore);
                    if filter.is_some_and(|ig| ig.is_excluded(&stage_rel)) {
                        return Err(Error::Invalid(super::po::tf(
                            "COPY {src}: the source is excluded by .dockerignore",
                            &[("src", src)],
                        )));
                    }
                    // Another stage's layers are seen only through an overlay,
                    // which the hash and the copy below mount in a child.
                    let src_view = match &source {
                        CopyRoot::Layers(stack) => {
                            Some(layers::prepare_new(images, stack, &mut all_ids)?)
                        }
                        CopyRoot::Host(_) => None,
                    };
                    // Cache key includes the ACTUAL bytes being copied, not just
                    // the src/dst strings — a file whose content changed must
                    // invalidate the cache from here on, same as Docker. An
                    // ignored file is not copied, so it does not move the key.
                    // A source this process cannot read (a subuid-owned 0700
                    // dir from an earlier stage, in root mode) can still be
                    // COPIED through the mapped-userns retry, but cannot be
                    // hashed. The key was the constant "unreadable": every
                    // later rebuild hit it and silently shipped the first
                    // build's bytes. Now it is unique to this build, so the
                    // step and everything after it is never served from the
                    // cache. Rootless, the hash runs as root over the build's
                    // user namespace and reads every file.
                    let hashed = match (&source, &src_view) {
                        (_, Some(v)) => layers::hash_in(v, &stage_rel),
                        (CopyRoot::Host(root), None) => safe_join(root, &stage_rel)
                            .and_then(|p| hash_path_content(&p, &stage_rel, filter)),
                        (CopyRoot::Layers(_), None) => Err(Error::Invalid(String::new())),
                    };
                    let content_hash = hashed.unwrap_or_else(|_| unhashable_source_key());
                    // The mode and the owner are part of the key for the same
                    // reason the content is: changing `--chmod=755` to `644`
                    // leaves src, dst and bytes identical, so without them the
                    // next build would reuse a cached layer carrying the OLD
                    // permissions and report success.
                    let perm_key = format!(
                        "{}:{}",
                        chmod.map(|m| format!("{m:o}")).unwrap_or_default(),
                        chown.as_deref().unwrap_or("")
                    );
                    let new_hash = hash_link(
                        &chain_hash,
                        &format!("COPY:{stage_rel}:{dst}:{content_hash}:{perm_key}"),
                    );
                    if stacked_from_cache(use_cache, &new_hash, &mut fs) {
                        chain_hash = new_hash;
                        // A cache hit is a step that succeeded. Skipping the
                        // `p.ok()` below left it to the next `step`/`Drop`,
                        // which close an open step as FAILED: a clean rebuild
                        // printed ✗ on every cached instruction and exited 0.
                        view.end();
                        continue;
                    }
                    let attrs = CopyAttrs {
                        chmod: *chmod,
                        chown: chown.as_deref(),
                    };
                    match &mut fs {
                        // COPY writes the tree directly (host-side
                        // `copy_into_rootfs_here`, or a `reexec_mapped` child
                        // for `--chown`) — it never execs into the build
                        // scaffold. So do NOT start the scaffold here: on a
                        // `FROM scratch` base the scaffold's keep-alive
                        // (`/bin/sh -c sleep infinity`) has no shell to exec
                        // until a COPY has placed one, and starting it eagerly
                        // failed the FIRST COPY with `exec /bin/sh: ENOENT`
                        // (exit 127) before the file it would have provided
                        // was in place. The scaffold is started lazily by the
                        // first `RUN`, by which point any `COPY /bin/sh` has
                        // already landed.
                        StageFs::Mounted(rootfs) => {
                            let CopyRoot::Host(root) = &source else {
                                return Err(mixed_modes());
                            };
                            copy_into_rootfs(
                                root,
                                rootfs,
                                &stage_rel,
                                dst,
                                &cur_workdir,
                                filter,
                                attrs,
                            )?;
                        }
                        StageFs::Layered(stack) => {
                            let step = layers::prepare_new(images, stack, &mut all_ids)?;
                            copy_into_layer(
                                &step,
                                &source,
                                src_view.as_ref(),
                                &stage_rel,
                                dst,
                                &cur_workdir,
                                filter.is_some(),
                                attrs,
                            )?;
                            stack.push(layers::seal(&step, use_cache.then_some(&*new_hash)));
                        }
                    }
                    chain_hash = new_hash;
                }
                Step::Run(run_step) => {
                    let cmdline = &run_step.cmdline;
                    // Cache key includes each mount's id+target (what could
                    // change the RUN's observable behavior across builds) but
                    // deliberately NOT the secret's value or the cache
                    // mount's current CONTENT — same choice upstream
                    // BuildKit makes for secrets: rotating a secret's content
                    // shouldn't by itself invalidate the cache, and hashing
                    // secret material into a file under `<root>/build-cache`
                    // would be its own small leak. A cache-mount HIT simply
                    // never touches its persistent directory at all (the RUN
                    // doesn't execute) — only a miss does.
                    let secret_key: String = run_step
                        .secret_mounts
                        .iter()
                        .map(|m| format!("{}={}", m.id, m.target.as_deref().unwrap_or("")))
                        .collect::<Vec<_>>()
                        .join(",");
                    let cache_key: String = run_step
                        .cache_mounts
                        .iter()
                        .map(|m| format!("{}={}", m.id, m.target))
                        .collect::<Vec<_>>()
                        .join(",");
                    let mount_key = format!("{secret_key}|{cache_key}");
                    let new_hash = hash_link(&chain_hash, &format!("RUN:{cmdline}:{mount_key}"));
                    if stacked_from_cache(use_cache, &new_hash, &mut fs) {
                        chain_hash = new_hash;
                        // A cache hit is a step that succeeded (see `COPY`).
                        view.end();
                        continue;
                    }
                    // Root mode runs every `RUN` of the stage in its one work
                    // container, over the tree it writes in place. Rootless, a
                    // `RUN` gets a work container of its own, whose init mounts
                    // the step's overlay; it is retired after the `RUN`, so that
                    // the upper can become a layer.
                    let (rootfs, step) = match &fs {
                        StageFs::Mounted(rootfs) => (rootfs.clone(), None),
                        StageFs::Layered(stack) => {
                            let step = layers::prepare_new(images, stack, &mut all_ids)?;
                            (step.merged().to_string_lossy().into_owned(), Some(step))
                        }
                    };
                    let work_id = step.as_ref().map_or(cur_id.as_str(), |s| s.id.as_str());
                    ensure_container(
                        images,
                        store,
                        &mut container,
                        work_id,
                        &rootfs,
                        from,
                        rootless,
                        net,
                    )?;
                    let c = container.as_ref().unwrap();
                    // A dead init would surface as `open ns: ENOENT` from the
                    // exec below — the symptom of the keep-alive bug, which
                    // named a syscall instead of what was gone.
                    if c.pid.is_some_and(is_zombie) {
                        return Err(Error::Invalid(
                            super::po::t(
                                "the build's work container exited before this RUN could \
                                 enter it — an engine defect; please report it",
                            )
                            .into(),
                        ));
                    }
                    // Where this process sees the tree the `RUN` runs on: the
                    // rootless overlay is mounted only inside the container,
                    // and its init is the way in.
                    let in_place = step.is_none().then_some(rootfs.as_str());
                    let seen = match (in_place, c.pid) {
                        (None, Some(pid)) => format!("/proc/{pid}/root"),
                        _ => rootfs.clone(),
                    };
                    let mut mounted = mount_run_secrets(c, run_step, secrets)?;
                    match mount_run_caches(c, run_step) {
                        Ok(cache_mounted) => mounted.extend(cache_mounted),
                        Err(e) => {
                            unmount_run_mounts(c, in_place, &mounted);
                            return Err(e);
                        }
                    }
                    let exports: String = cur_env.iter().map(|kv| sh_export(kv)).collect();
                    // On a live terminal the output goes into the fold; elsewhere it
                    // streams to the caller's stdio, as it always did.
                    let fold = if view.live { RunFold::open() } else { None };
                    let output_fd = fold.as_ref().map(RunFold::fd);
                    let exec_result: Result<i32> = match run_as(&seen, &cur_user) {
                        Err(e) => Err(e),
                        // Root: as before, one shell that makes the WORKDIR and runs.
                        Ok(None) => {
                            let shell = format!(
                                "mkdir -p {cur_workdir} && cd {cur_workdir}; {exports}{cmdline}"
                            );
                            let argv = vec!["/bin/sh".to_string(), "-c".to_string(), shell];
                            let overrides = runtime::ExecOverrides {
                                output_fd,
                                ..Default::default()
                            };
                            runtime::exec_with(c, &argv, false, &overrides).map_err(Into::into)
                        }
                        // The `USER` in effect (the base image's, or the last
                        // `USER` above this line), as Docker runs it. The
                        // WORKDIR is made by root first: a user cannot create
                        // `/app`, and Docker makes it as root too.
                        Ok(Some(ids)) => {
                            let mk = vec![
                                "/bin/sh".to_string(),
                                "-c".to_string(),
                                format!("mkdir -p {cur_workdir}"),
                            ];
                            runtime::exec(c, &mk, false)
                                .map_err(Error::from)
                                .and_then(|_| {
                                    let shell = format!("cd {cur_workdir}; {exports}{cmdline}");
                                    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), shell];
                                    let overrides = runtime::ExecOverrides {
                                        user: Some(ids),
                                        output_fd,
                                        ..Default::default()
                                    };
                                    runtime::exec_with(c, &argv, false, &overrides)
                                        .map_err(Into::into)
                                })
                        }
                    };
                    // Always unmount — success OR failure — same discipline as
                    // `retire_container`: a secret or cache bind-mount left
                    // attached when a `RUN` fails would otherwise leak into
                    // whatever touches this rootfs next.
                    unmount_run_mounts(c, in_place, &mounted);
                    // A `RUN` ends with its processes, as in Docker, where each
                    // one is its own container. Here the work container lives
                    // on between steps, so `RUN (while :; do ln -sfn /etc
                    // /app/x; done) &` kept running — through the cache
                    // snapshot, and through the next `COPY`, whose path checks
                    // it could race to write outside the rootfs.
                    let ended = match c.pid {
                        Some(init) => end_step_processes(init),
                        None => Ok(()),
                    };
                    // After `end_step_processes`: nothing of this RUN is left
                    // holding the pipe, so the reader reaches its end.
                    if let Some(f) = fold {
                        f.close();
                    }
                    // Rootless: the container goes, and its overlay with it,
                    // before the upper is read; the mount points of the
                    // `--mount`s are then taken out of what the step wrote.
                    if let Some(step) = &step {
                        retire_container(store, &mut container);
                        layers::remove_placeholders(step, &mounted);
                    }
                    ended?;
                    let code = exec_result?;
                    if code != 0 {
                        return Err(Error::Invalid(super::po::tf(
                            "RUN failed (exit {code}): {cmdline}",
                            &[("code", &code.to_string()), ("cmdline", cmdline)],
                        )));
                    }
                    if let (Some(step), StageFs::Layered(stack)) = (&step, &mut fs) {
                        stack.push(layers::seal(step, use_cache.then_some(&*new_hash)));
                    }
                    chain_hash = new_hash;
                }
            }
            // Closes the step with ✓ and the time. A `?` above leaves here
            // without reaching this line and the following `Drop`/`step` closes
            // it with ✗ — which is what you want: the instruction that blew up
            // stays marked as such.
            view.end();
        }
        view.finish();
        Ok(())
    })();
    retire_container(store, &mut container);

    match result {
        Ok(()) => {
            base.id = cur_id;
            base.fs = fs;
            base.env = cur_env;
            base.workdir = cur_workdir;
            base.user = cur_user;
            base.chain_hash = chain_hash;
            (all_ids, Ok(base))
        }
        Err(e) => (all_ids, Err(e)),
    }
}

/// Stacks the cached layer of `hash` on a rootless stage, when there is one.
/// `false` on a miss, and always without the cache or in root mode, which
/// never caches.
fn stacked_from_cache(use_cache: bool, hash: &str, fs: &mut StageFs) -> bool {
    let StageFs::Layered(stack) = fs else {
        return false;
    };
    match use_cache.then(|| layers::cached(hash)).flatten() {
        Some(diff) => {
            stack.push(diff);
            true
        }
        None => false,
    }
}

/// A stage of one mode reading another of the other: every stage of a build is
/// built in the engine's one mode, so this is an engine defect.
fn mixed_modes() -> Error {
    Error::Invalid(
        super::po::t(
            "a build mixed a mounted stage with a layered one — an engine defect; please report it",
        )
        .into(),
    )
}

/// A rootless `COPY`: in a child that mounts the step's overlay, and the
/// source stage's view when the source is another stage's layers, and copies
/// there as root over the build's user namespace (`__ovlrun copy`). That
/// child can give a file to any mapped user, so a `--chown` needs no retry.
#[allow(clippy::too_many_arguments)]
fn copy_into_layer(
    step: &layers::StepDir,
    source: &CopyRoot,
    src_view: Option<&layers::StepDir>,
    rel: &str,
    dst: &str,
    workdir: &str,
    filtered: bool,
    attrs: CopyAttrs<'_>,
) -> Result<()> {
    // Without a subordinate range the build's user namespace holds one uid,
    // so an owner other than root cannot be written: say so, as the flat
    // tree's copy did, rather than let `lchown` answer `EINVAL`.
    if attrs.chown.is_some_and(|c| !c.is_empty()) && !runtime::can_map_id_range() {
        return Err(chown_needs_a_range());
    }
    let (root, dirs) = match (source, src_view) {
        (_, Some(v)) => (v.merged(), vec![step.dir.as_path(), v.dir.as_path()]),
        (CopyRoot::Host(root), None) => (root.clone(), vec![step.dir.as_path()]),
        (CopyRoot::Layers(_), None) => return Err(mixed_modes()),
    };
    let mode = attrs.chmod.map(|m| format!("{m:o}")).unwrap_or_default();
    let (root, dest) = (root.to_string_lossy(), step.merged());
    layers::run_in(
        &dirs,
        &[
            "copy",
            &root,
            &dest.to_string_lossy(),
            rel,
            dst,
            workdir,
            if filtered { "1" } else { "0" },
            &mode,
            attrs.chown.unwrap_or(""),
        ],
    )
}

/// A rootless `COPY --chown` on a host without a subordinate range: the
/// build's user namespace holds one uid, so no other owner can be written.
fn chown_needs_a_range() -> Error {
    Error::Invalid(
        "COPY --chown: rootless needs a mapped user namespace (newuidmap/newgidmap \
         from the `uidmap` package) to set an owner other than your own"
            .to_string(),
    )
}

/// The cache-key part for a `COPY` source that could not be hashed: unique to
/// this call, so it never matches a cached step.
fn unhashable_source_key() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("unhashable-{}-{n}", generate_id())
}

/// Kills every process in the work container's pid namespace but its `init`,
/// and waits for them to be gone. An error when one outlives the deadline:
/// the next step must not run beside a process of the last one.
fn end_step_processes(init: i32) -> Result<()> {
    let Some(ns) = pid_ns_of(init) else {
        // The init itself is gone — and with it every process of its pidns.
        return Ok(());
    };
    // A work container without a pid namespace of its own would make "every
    // process in it" every process on the host. Nothing to scope: do nothing.
    if is_own_pid_ns(&ns) {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let left = processes_in_pid_ns(&ns, init);
        if left.is_empty() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Invalid(super::po::tf(
                "a process started by RUN did not exit when the step ended (pids {pids}) — the \
                 build stops rather than run the next step beside it",
                &[(
                    "pids",
                    &left
                        .iter()
                        .map(i32::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                )],
            )));
        }
        for pid in &left {
            // SAFETY: a plain kill(2); the pid was just read as a member of
            // this container's pid namespace, so a recycled number lands in
            // another namespace and is not in `left`.
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Whether `ns` is the pid namespace this process is in.
fn is_own_pid_ns(ns: &std::ffi::OsStr) -> bool {
    pid_ns_of(std::process::id() as i32).as_deref() == Some(ns)
}

/// The pid namespace a process is in, as the `/proc/<pid>/ns/pid` link names it.
fn pid_ns_of(pid: i32) -> Option<std::ffi::OsString> {
    std::fs::read_link(format!("/proc/{pid}/ns/pid"))
        .ok()
        .map(PathBuf::into_os_string)
}

/// Every LIVE process in pid namespace `ns` but `except`. A zombie does not
/// count: it runs nothing, and the work container's `sleep` init never reaps
/// what is reparented to it.
fn processes_in_pid_ns(ns: &std::ffi::OsStr, except: i32) -> Vec<i32> {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| pid != except)
        .filter(|&pid| pid_ns_of(pid).as_deref() == Some(ns))
        .filter(|&pid| !is_zombie(pid))
        .collect()
}

/// Whether `/proc/<pid>/stat` says the process is a zombie (`Z`) or dead (`X`).
fn is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|st| {
            // The state follows the `)` that closes the command name, which
            // may itself contain spaces and parentheses.
            let rest = &st[st.rfind(')')? + 1..];
            rest.split_whitespace().next().map(|s| s == "Z" || s == "X")
        })
        .unwrap_or(true)
}

/// Creates a working container over `(id, rootfs)` if one doesn't already
/// exist (a no-op right after a cache hit already positioned `container` at
/// `None`, meaning the current state has no live process yet). Left in
/// `*container` for the caller to move into `created` via `retire_container` —
/// see `build_one_stage`'s doc comment for why a `RUN`/`COPY` failing partway
/// through must not leak it.
#[allow(clippy::too_many_arguments)]
fn ensure_container(
    images: &ImageStore,
    store: &Store,
    container: &mut Option<Container>,
    id: &str,
    rootfs: &str,
    from_label: &str,
    rootless: bool,
    net: BuildNet,
) -> Result<()> {
    if container.is_some() {
        return Ok(());
    }
    let mut c = work_container(id, from_label, rootless);
    let uplink = WorkUplink::of(net, runtime::is_rootless());
    c.net_mode = Some(net.record_mode().to_string());
    // The rootful uplink's address is leased before the start, as `run` does:
    // the veth hook addresses `eth0` with it, and `retire_container` returns it
    // off the record.
    let uplink_ip = if uplink == WorkUplink::Rootful {
        let ip = delonix_sdn::ipam::allocate(delonix_sdn::uplink::UPLINK_PREFIX, id)?;
        c.ip = Some(ip.clone());
        Some(ip)
    } else {
        None
    };
    let launch = work_launch(rootfs, net, uplink, uplink_ip.clone());
    // The same `WorkloadRuntime` `run` and `start` use: one path from a `Launch` to
    // the engine, so the build's work container cannot drift from a container's
    // spawn specification (the literal it had here was a second builder).
    let created = super::container::with_host_workload(images, store, |w| {
        delonix_compute::launch::WorkloadRuntime::create(w, &mut c, &launch)
    });
    if let Err(e) = created {
        // A start that never happened keeps no lease.
        delonix_sdn::uplink::reap_own_uplink(&c);
        return Err(e);
    }
    *container = Some(c);
    Ok(())
}

/// The network a build's `RUN` steps get (`build --network`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildNet {
    /// A network namespace of its own with the NAT uplink `run` gives by
    /// default: slirp4netns rootless (started with `--disable-host-loopback`),
    /// veth and bridge rootful. A `RUN` still fetches packages, but it does not
    /// reach what only listens on the host's loopback.
    Default,
    /// The host's network namespace, loopback included. Only on request:
    /// building someone else's Dockerfile this way hands it the host's local
    /// databases, dashboards and APIs.
    Host,
    /// A network namespace with only loopback (#1083).
    None,
}

impl BuildNet {
    /// `--network`'s value; clap already refused anything else.
    pub fn parse(s: &str) -> Self {
        match s {
            "host" => Self::Host,
            "none" => Self::None,
            _ => Self::Default,
        }
    }

    /// The `net_mode` the work container's record carries, in `run --net`'s
    /// words: the reaping of a rootful uplink keys on `private`.
    fn record_mode(self) -> &'static str {
        match self {
            Self::Default => "private",
            Self::Host => "host",
            Self::None => "none",
        }
    }
}

/// Which outbound uplink the work container's own netns gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkUplink {
    /// None: the host's netns (`host`) or loopback only (`none`).
    Nothing,
    /// slirp4netns, when the engine runs without privilege.
    Rootless,
    /// veth to the NAT bridge, when it runs with privilege.
    Rootful,
}

impl WorkUplink {
    fn of(net: BuildNet, rootless: bool) -> Self {
        match (net, rootless) {
            (BuildNet::Default, true) => Self::Rootless,
            (BuildNet::Default, false) => Self::Rootful,
            _ => Self::Nothing,
        }
    }
}

/// The work container's keep-alive, run by the base image's `/bin/sh -c`.
///
/// The `exec` is load-bearing: it makes `sleep` the pid namespace's init
/// ITSELF. A shell that does not exec the last command of `-c` on its own —
/// dash, Debian's and Ubuntu's `/bin/sh` — otherwise stays as init with `sleep`
/// as its child, and `end_step_processes`, which kills every process but init
/// when a `RUN` ends, killed that child. The shell then exited 137, and the
/// next `RUN` failed with `open ns: ENOENT` on the dead init: any Dockerfile on
/// a Debian base with two uncached `RUN`s in a row. busybox `sh` (alpine)
/// already exec'd, which is why it went unseen there.
const WORK_INIT: &str = "exec sleep infinity";

/// The build's work container: `sleep infinity` over the stage's rootfs, each
/// `RUN` executed into it.
fn work_container(id: &str, from_label: &str, rootless: bool) -> Container {
    let mut c = Container::new(
        id.to_string(),
        format!("dlx-build-{}", &id[..8.min(id.len())]),
        from_label.to_string(),
        vec!["/bin/sh".into(), "-c".into(), WORK_INIT.into()],
        "max".into(),
    );
    c.userns = rootless;
    // The engine's slice, not a workload's default share: see `build_cpus`.
    c.cpus = runtime::build_cpus();
    c
}

/// How the work container starts: detached, with no mounts, no log and no
/// published port, on the network `net` names. `default` is `run`'s default
/// network, `host` the host's netns, and `none` a netns of its own with only
/// loopback, as `run --net none`.
fn work_launch(
    rootfs: &str,
    net: BuildNet,
    uplink: WorkUplink,
    uplink_ip: Option<String>,
) -> delonix_compute::launch::Launch {
    delonix_compute::launch::Launch {
        rootfs: rootfs.to_string(),
        mounts: vec![],
        detach: true,
        tty: false,
        stdin_open: false,
        second_pass: false,
        net_none: net == BuildNet::None,
        custom_net: None,
        pod: false,
        attached_ip: None,
        slirp_ports: vec![],
        rootless_uplink: uplink == WorkUplink::Rootless,
        rootful_uplink: uplink == WorkUplink::Rootful,
        uplink_ip,
        pod_infra_pid: None,
        pod_shared_pid: false,
        pod_pidns_pid: None,
        apparmor: None,
        log_path: None,
        replaces_record: false,
        auto_remove: false,
    }
}

/// Stops the live container (if any) — its id was already recorded in
/// `all_ids` when it was created, so stopping here is all that's left to do;
/// the caller's final cleanup pass removes it by id regardless. Called both
/// mid-loop — right before a cache hit replaces the "current state" with a
/// cloned snapshot, so the container that was tracking the OLD state gets
/// torn down instead of silently abandoned mid-build — and once,
/// unconditionally, after the step loop ends (success OR failure: a
/// `RUN`/`COPY` failing partway through must not leak a still-running
/// container).
///
/// Stopped with NO grace period. Its PID 1 is `sleep infinity`, which ignores
/// SIGTERM, so the 5 s it used to be given were always spent in full: measured,
/// 5.4 s of an incremental rebuild's 7.1 s sat between the last `RUN` and the
/// packaging, paid once per stage and again on every cache hit after a miss.
/// It is a throwaway container whose writes are already on disk; there is
/// nothing for a grace period to protect.
///
/// Its uplink goes with it. A slirp does not exit with its target, so it is
/// reaped by the pid it served; a rootful uplink's veth dies with the netns,
/// and only its address lease is left to return. Both are no-ops for `host` and
/// `none`.
fn retire_container(store: &Store, container: &mut Option<Container>) {
    if let Some(mut c) = container.take() {
        let pid = c.pid;
        let _ = runtime::stop(store, &mut c, 0);
        if let Some(pid) = pid {
            delonix_sdn::run_network::reap_own_slirp(&c, pid);
        }
        delonix_sdn::uplink::reap_own_uplink(&c);
    }
}

/// Bind-mounts each `RUN --mount=type=secret` into the LIVE working container
/// right before its `exec`, via `runtime::mount_live` (the same primitive
/// `container update --volume-add` already uses to hot-plug a mount into a
/// running container — proven live, just never exercised against a `build`
/// working container before this). Because the mount lives only in the
/// container's OWN (already-`unshare`d) mount namespace, it's invisible from
/// the host-side view of the same rootfs directory that `commit_flat_rootfs`/
/// the layer cache read — the secret's value structurally cannot reach a
/// layer or a cache snapshot. All-or-nothing: a partial failure (including a
/// `required=true` mount with no matching `--secret`) unmounts whatever
/// already succeeded before returning the error.
fn mount_run_secrets(
    container: &Container,
    run_step: &RunStep,
    secrets: &HashMap<String, PathBuf>,
) -> Result<Vec<String>> {
    let mut mounted: Vec<String> = Vec::new();
    for m in &run_step.secret_mounts {
        let Some(src) = secrets.get(&m.id) else {
            if m.required {
                for t in &mounted {
                    let _ = runtime::unmount_live(container, t);
                }
                return Err(Error::Invalid(super::po::tf(
                    "RUN --mount=type=secret,id={id}: required secret not provided (use --secret id={id},src=<path>)",
                    &[("id", &m.id)],
                )));
            }
            continue;
        };
        let target = m
            .target
            .clone()
            .unwrap_or_else(|| format!("/run/secrets/{}", m.id));
        match runtime::mount_live(
            container,
            &delonix_compute::Mount {
                source: src.to_string_lossy().into_owned(),
                target: target.clone(),
                readonly: true,
                propagation: None,
                optional: false,
            },
        ) {
            // Only a mount that was actually STACKED goes on the teardown
            // list — `unmount_run_mounts` detaches whatever is on it, and a
            // target that already carried this exact object was left alone.
            // A secret's target (`/run/secrets/<id>`) is not a path the engine
            // mounts, so this arm is not expected to fire; it is handled
            // because the alternative is a silent unmount of someone else's
            // mount if it ever does.
            Ok(runtime::LiveMount::Attached) => mounted.push(target),
            Ok(runtime::LiveMount::AlreadyPresent) => {}
            Err(e) => {
                for t in &mounted {
                    let _ = runtime::unmount_live(container, t);
                }
                return Err(e.into());
            }
        }
    }
    Ok(mounted)
}

/// `<root>/build-cache/mounts/<sha256(id)>` — the persistent directory a
/// `RUN --mount=type=cache,id=<id>` reuses across builds and across
/// Dockerfiles. Hashed, never the raw `id` used as a path component
/// directly: an omitted `id` defaults to `target=<path>` (see
/// `delonix_oci::build::parse_cache_mount`), an arbitrary string an
/// untrusted Dockerfile controls — the same class of traversal risk
/// `COPY`'s `confine_to`/`safe_join` already guard against elsewhere in this
/// file, sidestepped here for free by hashing rather than sanitizing.
fn cache_mount_dir(id: &str) -> PathBuf {
    let mut h = Sha256::new();
    h.update(id.as_bytes());
    build_cache_dir()
        .join("mounts")
        .join(format!("{:x}", h.finalize()))
}

/// Bind-mounts each `RUN --mount=type=cache` into the LIVE working
/// container, same mechanism as [`mount_run_secrets`] — but read-write, and
/// sourced from [`cache_mount_dir`] (created on first use, kept forever;
/// there is no GC/TTL yet, same honestly-stated gap the layer cache already
/// has). All-or-nothing, same discipline as `mount_run_secrets`.
fn mount_run_caches(container: &Container, run_step: &RunStep) -> Result<Vec<String>> {
    let mut mounted: Vec<String> = Vec::new();
    for m in &run_step.cache_mounts {
        let dir = cache_mount_dir(&m.id);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            for t in &mounted {
                let _ = runtime::unmount_live(container, t);
            }
            return Err(e.into());
        }
        match runtime::mount_live(
            container,
            &delonix_compute::Mount {
                source: dir.to_string_lossy().into_owned(),
                target: m.target.clone(),
                readonly: false,
                propagation: None,
                optional: false,
            },
        ) {
            // Same teardown rule as `mount_run_secrets`. A cache mount's
            // `target` comes from the Dockerfile, so unlike a secret's it CAN
            // name a path the engine mounts — and its source is always
            // `cache_mount_dir`, never the same object as such a target, so in
            // practice it stacks and is torn down normally.
            Ok(runtime::LiveMount::Attached) => mounted.push(m.target.clone()),
            Ok(runtime::LiveMount::AlreadyPresent) => {}
            Err(e) => {
                for t in &mounted {
                    let _ = runtime::unmount_live(container, t);
                }
                return Err(e.into());
            }
        }
    }
    Ok(mounted)
}

/// Undoes [`mount_run_secrets`]/[`mount_run_caches`]: unmounts each target,
/// then, for a tree written in place (`Some(rootfs)`, root mode), removes the
/// (now-empty) mountpoint placeholder `mount_live` created on the rootfs
/// before mounting over it — without this, an empty
/// `/run/secrets/<id>` file/directory (or a cache mount's empty target)
/// would survive into the next cache snapshot/commit. `cur_rootfs` is the
/// SAME confinement boundary `COPY`'s `confine_to`/`safe_join` already
/// use — a mount `target` is always an absolute, `mount_target_safe`-checked
/// path (validated inside `mount_live` itself), but resolving it against the
/// rootfs still goes through `confine_to` here for defense in depth. Never
/// touches the mount SOURCE — a cache mount's persistent directory (unlike a
/// secret's ephemeral value) is meant to survive exactly this call.
/// Best-effort throughout: called on both the success and failure path of a
/// `RUN`, same discipline as `retire_container`.
/// Rootless (`None`), the placeholders are in the step's upper, and
/// `layers::remove_placeholders` takes them out once the container is gone.
fn unmount_run_mounts(container: &Container, in_place: Option<&str>, targets: &[String]) {
    for target in targets {
        let _ = runtime::unmount_live(container, target);
        let Some(cur_rootfs) = in_place else {
            continue;
        };
        let Ok(canon_base) = canonical_base(Path::new(cur_rootfs)) else {
            continue;
        };
        let placeholder = Path::new(cur_rootfs).join(target.trim_start_matches('/'));
        if let Ok(real) = confine_to(&canon_base, &placeholder) {
            let _ = std::fs::remove_file(&real);
            let _ = std::fs::remove_dir(&real); // in case the placeholder was a directory
        }
    }
}

/// Where a `COPY` reads from.
enum CopyRoot {
    /// A directory this process reads: the build context, or a stage of root
    /// mode, mounted on the host.
    Host(PathBuf),
    /// A rootless stage's (or `--from` image's) stack, which only an overlay
    /// mounted in a child shows.
    Layers(Layers),
}

/// Resolves a `COPY [--from=<stage>] <src> <dst>`'s SOURCE side: what it reads
/// from, and the source path relative to it, checked to stay inside it (the
/// path is hashed for the cache key BEFORE the copy gets to confine it, so a
/// `..` here read, and hashed, files outside).
fn resolve_copy_source(
    context: &Path,
    stages: &HashMap<String, StageResult>,
    image_sources: &HashMap<String, StageResult>,
    src: &str,
    from: &Option<String>,
) -> Result<(CopyRoot, String)> {
    match from {
        Some(stage_ref) => {
            let src_stage = stages.get(stage_ref).or_else(|| image_sources.get(stage_ref)).ok_or_else(|| {
                Error::Invalid(super::po::tf(
                    "COPY --from={stage_ref}: unknown stage (only stages ALREADY defined before this point in the Dockerfile are visible)",
                    &[("stage_ref", stage_ref)],
                ))
            })?;
            let rel = src.trim_start_matches('/').to_string();
            safe_join(Path::new("/"), &rel)?;
            let root = match &src_stage.fs {
                StageFs::Mounted(rootfs) => CopyRoot::Host(PathBuf::from(rootfs)),
                StageFs::Layered(stack) => CopyRoot::Layers(stack.clone()),
            };
            Ok((root, rel))
        }
        None => {
            safe_join(context, src)?;
            Ok((CopyRoot::Host(context.to_path_buf()), src.to_string()))
        }
    }
}

/// The full orchestration of a build (parse → one working container per stage
/// → RUN/COPY → commit). Extracted from `run()` to be reused by `delonix
/// image apply` (`kind: Image`, `spec.build`) without duplicating logic.
#[allow(clippy::too_many_arguments)]
pub fn build_from_spec(
    context: &Path,
    dockerfile_path: &Path,
    tag: &str,
    build_args: &[(String, String)],
    use_cache: bool,
    secrets: &HashMap<String, PathBuf>,
    platform: Option<&str>,
    target: Option<&str>,
    net: BuildNet,
) -> Result<Image> {
    if !tag.is_empty() {
        delonix_oci::image::check_reference(tag)?;
    }
    let (images, store) = open_stores()?;
    let text = std::fs::read_to_string(dockerfile_path).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf(
                "could not read {path}",
                &[("path", &dockerfile_path.display().to_string())],
            )
        ))
    })?;
    let df = parse_dockerfile_with_args(&text, build_args)?;
    if let Some(signal) = &df.declared.stop_signal {
        super::container::check_stop_signal("STOPSIGNAL", signal)?;
    }
    for what in &df.ignored {
        super::output::warn(what);
    }
    // `Some(idx)`: stop at `df.stages[idx]` and package IT, skipping the
    // Dockerfile's own final stage and any stage after `idx` entirely (same
    // as `docker build --target`). `None`: the default final stage (either
    // no `--target` was given, or it named the final stage explicitly).
    let target_idx: Option<usize> = match target {
        Some(t) => delonix_oci::build::resolve_target_stage(&df, t)?,
        None => None,
    };
    let rootless = runtime::is_rootless();
    let arch = platform.unwrap_or_else(|| delonix_oci::build::oci_arch());

    // Fail fast, before touching anything: a cross-arch build needs the
    // host's OWN binfmt_misc/qemu-user-static already registered (a separate,
    // explicit, privileged host operation this engine never manages — same as
    // `docker run --privileged tonistiigi/binfmt --install all` is for real
    // Docker/buildx). Best-effort: unreadable `/proc` just skips the check —
    // never blocks a normal same-arch build over it.
    if let Some(requested) = platform {
        if requested != delonix_oci::build::oci_arch() {
            let marker = format!("/proc/sys/fs/binfmt_misc/qemu-{requested}");
            if let Ok(contents) = std::fs::read_to_string(&marker) {
                if !contents.contains("enabled") {
                    return Err(Error::Invalid(super::po::tf(
                        "--platform linux/{requested}: the binfmt_misc interpreter '{marker}' exists but is not active — without this, RUNs in this image will fail with 'Exec format error'",
                        &[("requested", requested), ("marker", &marker)],
                    )));
                }
            } else if std::path::Path::new("/proc/sys/fs/binfmt_misc").exists() {
                return Err(Error::Invalid(super::po::tf(
                    "--platform linux/{requested}: no binfmt_misc interpreter registered for '{requested}' — install qemu-user-static and register it on the host before running a cross-arch build (e.g.: `docker run --privileged --rm tonistiigi/binfmt --install {requested}`); without this, RUNs in this image will fail with 'Exec format error'",
                    &[("requested", requested)],
                )));
            }
        }
    }

    // The stage actually being packaged — `df.stages[idx]` when `--target`
    // stops short of the Dockerfile's own final stage, else that final stage
    // itself (`df.from`/`df.steps`, unchanged from before `--target` existed).
    let (final_from, final_steps): (&str, &[delonix_oci::build::Step]) = match target_idx {
        Some(idx) => (df.stages[idx].from.as_str(), &df.stages[idx].steps),
        None => (df.from.as_str(), &df.steps),
    };

    // Fail fast (before building anything) in the one root-mode gap: the FINAL
    // stage's `FROM` naming an earlier stage rather than a real image — see the
    // module doc comment for why. Determined purely from `df`, no I/O needed.
    // Only stages BEFORE the one being packaged count as "earlier" — with
    // `--target`, a later stage's name/index is simply unbuilt, not a stage
    // this one could reference at all.
    if !rootless {
        let earlier = target_idx.unwrap_or(df.stages.len());
        let final_from_is_stage = df.stages[..earlier]
            .iter()
            .any(|s| s.name.as_deref() == Some(final_from))
            || final_from.parse::<usize>().is_ok_and(|i| i < earlier);
        if final_from_is_stage {
            return Err(Error::Invalid(super::po::tf(
                "multi-stage build in root mode (overlay): the final stage (`FROM {from}`) must be a real image — `FROM <earlier-stage>` in the final stage is only supported in rootless (no OCI lineage to preserve)",
                &[("from", final_from)],
            )));
        }
    }

    let mut stages: HashMap<String, StageResult> = HashMap::new();
    let mut all_ids: Vec<String> = Vec::new();

    // How the steps are drawn is `StepView`'s decision: one live line per
    // stage on a terminal, with the `RUN` output folded, and one line per
    // instruction everywhere else (`DELONIX_VERBOSE=1` forces the latter).
    //
    // There is no plan of `○` lines up front any more. It printed every
    // instruction once before the build and again as it ran; the live line's
    // `[n/N]` counter answers «how much is left» without the second list.
    let mut p = super::output::Progress::new();
    let stages_built = target_idx.map_or(df.stages.len(), |idx| idx + 1);

    let build_result: Result<Image> = (|| {
        for (idx, stage) in df.stages[..stages_built].iter().enumerate() {
            let (ids, result) = build_one_stage(
                &store,
                &images,
                context,
                &stage.from,
                &stage.steps,
                &stages,
                use_cache,
                secrets,
                platform,
                net,
                stage_label(stage.name.as_deref(), &stage.from),
                &mut p,
            );
            // Track EVERY id this stage allocated for cleanup BEFORE
            // propagating a step failure — otherwise a `RUN`/`COPY` that fails
            // partway through leaks it (it was already created; only the
            // caller's error handling would know to tear it down).
            all_ids.extend(ids);
            let result = result?;
            if let Some(name) = &stage.name {
                stages.insert(name.clone(), result.clone());
            }
            stages.insert(idx.to_string(), result);
        }

        // With `--target` naming an intermediate stage, that stage was just
        // built inside the loop above — reuse its result instead of a second,
        // redundant `build_one_stage` call (which would also be wrong: its
        // `from`/`steps` already served as `final_from`/`final_steps`, but a
        // second build would allocate a SECOND container for the same stage).
        let final_state = match target_idx {
            Some(idx) => stages
                .get(&idx.to_string())
                .cloned()
                .expect("stage just inserted by the loop above"),
            None => {
                let (ids, final_state) = build_one_stage(
                    &store,
                    &images,
                    context,
                    final_from,
                    final_steps,
                    &stages,
                    use_cache,
                    secrets,
                    platform,
                    net,
                    stage_label(df.last_name.as_deref(), final_from),
                    &mut p,
                );
                all_ids.extend(ids);
                final_state?
            }
        };
        let id = final_state.id.clone();
        // Packaging is the slowest step of a build with a large rootfs, and it
        // was the only stretch with no signal at all.
        p.step(super::po::t("Packaging the image"), "📦");

        if rootless {
            // `CMD`/`ENTRYPOINT`/`USER`/`ENV`/`WORKDIR`/`HEALTHCHECK` land on
            // `df` unconditionally wherever they're written in the file
            // (this parser doesn't scope them per stage — see the module's
            // own `Dockerfile` doc comment) — they may belong to a stage
            // AFTER the one `--target` stops at, one that is never built.
            // Applying them there would leak instructions from code that
            // never ran into the packaged image. `final_state`'s own fields
            // are already fully correct on their own (base image config +
            // every step the TARGET stage itself executed — see
            // `build_one_stage`), so a targeted intermediate build skips the
            // document-level overrides entirely and trusts them as-is.
            let targeting_intermediate = target_idx.is_some();
            let cmd = if targeting_intermediate || df.cmd.is_empty() {
                final_state.cmd.clone()
            } else {
                df.cmd.clone()
            };
            let entrypoint = if targeting_intermediate || df.entrypoint.is_empty() {
                final_state.entrypoint.clone()
            } else {
                df.entrypoint.clone()
            };
            // `final_state.env` is the base image's environment plus every
            // `ENV` the built stage executed, each already expanded and
            // replacing its key. Appending `df.env` on top (as this did)
            // added the RAW values a second time, and the later duplicate
            // wins: `ENV PATH=/app/.venv/bin:$PATH` packaged an image whose
            // PATH was that literal string.
            let env = final_state.env.clone();
            let workdir = if targeting_intermediate {
                final_state.workdir.clone()
            } else {
                df.workdir
                    .clone()
                    .unwrap_or_else(|| final_state.workdir.clone())
            };
            let user = if targeting_intermediate || df.user.is_empty() {
                final_state.user.clone()
            } else {
                df.user.clone()
            };
            let healthcheck = if targeting_intermediate {
                final_state
                    .image
                    .as_ref()
                    .and_then(|i| i.config.healthcheck.clone())
            } else {
                // The file's `HEALTHCHECK`, with the base as fallback — the
                // same precedence the overlay (root) path already used in
                // `build_image`. Without it, the same Dockerfile produced
                // different images depending on the engine's mode.
                df.healthcheck.clone().or_else(|| {
                    final_state
                        .image
                        .as_ref()
                        .and_then(|i| i.config.healthcheck.clone())
                })
            };
            // Same precedence as `healthcheck`/`build_image`: EXPOSE MERGES with
            // the base's exposed ports rather than replacing them (Docker
            // semantics). For an intermediate target there is no new EXPOSE of
            // its own to add, so it is just the base's set.
            let exposed_ports = {
                let mut ports = final_state
                    .image
                    .as_ref()
                    .map(|i| i.config.exposed_ports.clone())
                    .unwrap_or_default();
                if !targeting_intermediate {
                    for e in &df.expose {
                        if !ports.contains(e) {
                            ports.push(e.clone());
                        }
                    }
                }
                ports
            };
            let StageFs::Layered(stack) = &final_state.fs else {
                return Err(mixed_modes());
            };
            commit_flat_rootless(
                &images,
                stack,
                &mut all_ids,
                cmd,
                entrypoint,
                env,
                workdir,
                user,
                tag,
                arch,
                healthcheck,
                exposed_ports,
                &df.declared_over(target_idx, &|from| {
                    match &final_state.image {
                        Some(base) => images.declared(base),
                        // `FROM <stage>`: the state no longer has the image it started from.
                        None => images
                            .resolve(from)
                            .map(|base| images.declared(&base))
                            .unwrap_or_default(),
                    }
                }),
            )
        } else {
            // `build_image` reads CMD/ENTRYPOINT/USER/ENV/WORKDIR/HEALTHCHECK
            // straight off `&df` — the document-global fields the comment
            // above explains are NOT necessarily the target stage's own.
            // Fixing that needs `build_image` itself to take the resolved
            // values `commit_flat_rootless` above already computes
            // correctly, which is `delonix-oci` surgery beyond this
            // feature's scope — refuse rather than risk silently packaging
            // an intermediate stage with instructions from a later, unbuilt
            // one baked in.
            if target_idx.is_some() {
                return Err(Error::Invalid(
                    "--target naming an intermediate stage is not supported in root mode \
                     (overlay) — only rootless resolves the target's own CMD/ENTRYPOINT/USER/\
                     ENV/WORKDIR/HEALTHCHECK correctly; targeting the Dockerfile's own final \
                     stage works in both modes"
                        .to_string(),
                ));
            }
            let Some(base_image) = &final_state.image else {
                return Err(Error::Invalid(super::po::tf(
                    "multi-stage build in root mode (overlay): the final stage (`FROM {from}`) must be a real image — `FROM <earlier-stage>` in the final stage is only supported in rootless (no OCI lineage to preserve)",
                    &[("from", &df.from)],
                )));
            };
            let layer = images.commit_upper(&id)?;
            Ok(images.build_image(base_image, layer, &df, tag, arch)?)
        }
    })();
    // Closes the packaging step according to the RESULT. Without this the `Drop`
    // always closed it with ✗ — caught on the first validation build, on a build
    // that had run fine and printed the image id right afterwards. An indicator
    // that says "failed" over successful work is exactly the dishonest reporting
    // this series spent the week pulling out of the engine, and it would have
    // come in through the very feature that exists to show it.
    // On the ERROR path there's nothing to do: `p`'s `Drop`/`close_line('✗')`
    // marks it as failed on scope exit. The branch was written
    // `Err(_) => drop(&p)`, which drops the REFERENCE and does absolutely
    // nothing — the intended effect came entirely from the `Drop` that happened
    // right afterwards anyway. It stated an intent the code didn't carry out, and
    // CI's `clippy -D warnings` rejected it.
    if build_result.is_ok() {
        p.ok();
    }

    // SBOM (M03): every image THIS engine builds gets one automatically,
    // without a separate command to remember to run. Best-effort by
    // `write_sbom`'s own design (an image with no package database this
    // scanner reads — `scratch` — has nothing to list, and that is not a
    // build failure); an unexpected failure here is only WARNED, never
    // turned into a build failure — the image already committed
    // successfully, and refusing to hand it back over a metadata side-effect
    // would be a worse outcome than a missing SBOM.
    if let Ok(img) = &build_result {
        match super::scan::write_sbom(&images, img) {
            Ok(_) => {}
            Err(e) => super::output::warn(&super::po::tf(
                "could not write the SBOM for {img}: {err}",
                &[("img", &img.short_id()), ("err", &e.to_string())],
            )),
        }
    }

    // Best-effort cleanup of EVERY id allocated during the build (whether or
    // not it ever got a live container/Store record — see `build_one_stage`'s
    // doc comment on why an id can have none) — never hides the build/commit
    // error (`build_result` alone decides the outcome). `unmount_rootfs` alone
    // does not delete a container's directory (it keeps what a REAL container
    // needs to restart), and a build's are never restarted, so each one goes
    // whole: unmounted first, so that root mode's `merged` mountpoint is clean,
    // then removed with the overlay's scratch (`layers::remove_dir`).
    remove_build_ids(&store, &images, &all_ids);

    build_result
}

/// Removes what a build made under each id: its work container, its mount,
/// and its directory with the overlay's scratch. Best-effort, so that it never
/// hides the build's own error.
fn remove_build_ids(store: &Store, images: &ImageStore, ids: &[String]) {
    for id in ids {
        if let Ok(c) = store.load(id) {
            let _ = runtime::remove(store, &c, true);
        }
        let _ = images.unmount_rootfs(id);
        layers::remove_dir(&images.container_path(id));
    }
}

/// A container stage of a VM image's recipe (`FROM --container`, ADR-0113
/// P2), built and still standing, for [`with_container_stage`]'s caller to
/// copy files out of.
pub(crate) struct ContainerStage<'a> {
    images: &'a ImageStore,
    fs: &'a StageFs,
    ids: &'a mut Vec<String>,
}

impl ContainerStage<'_> {
    /// Copies `src`, a file or a directory at an absolute path of the stage,
    /// to `out/<its name>` on this host, and returns that path.
    ///
    /// The copy runs where the stage's tree is readable whoever owns its
    /// files: rootless, in a child that mounts the stack and is root over the
    /// build's user namespace, so what it writes belongs to the invoking user.
    pub(crate) fn copy_out(&mut self, src: &str, out: &Path) -> Result<PathBuf> {
        let rel = src.trim_start_matches('/').trim_end_matches('/');
        safe_join(Path::new("/"), rel)?;
        let name = Path::new(rel)
            .file_name()
            .ok_or_else(|| {
                Error::Invalid(super::po::tf(
                    "{src} names no file to copy out of the container",
                    &[("src", src)],
                ))
            })?
            .to_string_lossy()
            .into_owned();
        // `/<name>`: a file lands at that path, and a directory's contents go
        // into it, as `COPY <dir> /<name>` does.
        let dst = format!("/{name}");
        let out_s = out.to_string_lossy();
        match self.fs {
            StageFs::Layered(stack) => {
                let view = layers::prepare_new(self.images, stack, self.ids)?;
                let merged = view.merged();
                layers::run_in(
                    &[&view.dir],
                    &[
                        "copy",
                        &merged.to_string_lossy(),
                        &out_s,
                        rel,
                        &dst,
                        "/",
                        "0",
                        "",
                        "",
                    ],
                )?;
            }
            StageFs::Mounted(rootfs) => copy_into_rootfs_here(
                Path::new(rootfs),
                &out_s,
                rel,
                &dst,
                "/",
                None,
                CopyAttrs {
                    chmod: None,
                    chown: None,
                },
            )?,
        }
        Ok(out.join(name))
    }
}

/// Builds one container stage of a VM image's recipe (`FROM --container`,
/// ADR-0113 P2) exactly as a Dockerfile's stage is built — the same work
/// container, network, cache and progress — then hands it to `f`, and removes
/// it whatever `f` returned.
#[allow(clippy::too_many_arguments)]
pub(crate) fn with_container_stage<T>(
    context: &Path,
    from: &str,
    steps: &[Step],
    use_cache: bool,
    net: BuildNet,
    label: String,
    p: &mut super::output::Progress,
    f: impl FnOnce(&mut ContainerStage<'_>) -> Result<T>,
) -> Result<T> {
    let (images, store) = open_stores()?;
    let (mut ids, built) = build_one_stage(
        &store,
        &images,
        context,
        from,
        steps,
        &HashMap::new(),
        use_cache,
        &HashMap::new(),
        None,
        net,
        label,
        p,
    );
    let result = built.and_then(|stage| {
        f(&mut ContainerStage {
            images: &images,
            fs: &stage.fs,
            ids: &mut ids,
        })
    });
    remove_build_ids(&store, &images, &ids);
    result
}

/// Packages and commits a **rootless** build: the whole stack, seen through
/// one more overlay, tarred into the image's one squashed layer.
///
/// The tar is made in a child that mounts that overlay and is root over the
/// build's user namespace (`__ovlrun tar`): a `RUN` with `apt`/`dpkg` leaves
/// subuid files with restricted modes (`aux-cache` 0600, `partial` dirs 0700)
/// that the REAL user cannot read, and the tar records uid 0, not the subuid
/// number — more correct for an OCI layer. The parent reads it back (it is
/// left 0644) to store it in the CAS.
#[allow(clippy::too_many_arguments)]
fn commit_flat_rootless(
    images: &delonix_oci::ImageStore,
    stack: &Layers,
    ids: &mut Vec<String>,
    cmd: Vec<String>,
    entrypoint: Vec<String>,
    env: Vec<String>,
    workdir: String,
    user: String,
    tag: &str,
    arch: &str,
    healthcheck: Option<Vec<String>>,
    exposed_ports: Vec<String>,
    declared: &delonix_oci::image::Declared,
) -> Result<Image> {
    let view = layers::prepare_new(images, stack, ids)?;
    let tar_path = std::env::temp_dir().join(format!("delonix-build-{}.tar", view.id));
    let tar_str = tar_path.to_string_lossy().to_string();
    let result = layers::run_in(
        &[&view.dir],
        &["tar", &view.merged().to_string_lossy(), &tar_str],
    )
    .and_then(|()| {
        std::fs::read(&tar_path).map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::t("reading build tar (mapped userns)")
            ))
        })
    })
    .and_then(|bytes| {
        images
            .commit_flat_rootfs_from_tar(
                bytes,
                cmd,
                entrypoint,
                env,
                workdir,
                user,
                tag,
                arch,
                healthcheck,
                exposed_ports,
                declared,
            )
            .map_err(Into::into)
    });
    let _ = std::fs::remove_file(&tar_path); // best-effort, never hides the result
    result
}

/// Synthesizes a safe `export KEY='VALUE'; ` for the `/bin/sh -c` of each `RUN`.
/// The **value** goes in single-quotes because base images ship
/// ENV with spaces — the classic is `PHPIZE_DEPS="autoconf dpkg-dev file g++ …"`
/// from the whole `php`/`frankenphp` image. Without the quotes, `export PHPIZE_DEPS=autoconf
/// dpkg-dev …` makes the shell treat `dpkg-dev` as a second name to export →
/// `export: dpkg-dev: bad variable name`, and the **entire** `RUN` of that image fails.
/// Single-quotes inside the value become `'\''` (close, escape a literal quote, reopen).
fn sh_export(kv: &str) -> String {
    match kv.split_once('=') {
        Some((key, val)) => format!("export {key}='{}'; ", val.replace('\'', "'\\''")),
        // Without `=` it is not an assignment — leave it as is (degenerate case).
        None => format!("export {kv}; "),
    }
}

/// Expands `$VAR`/`${VAR}` in an `ENV` instruction's value against the
/// environment accumulated SO FAR (`cur_env`: the base image's own env, plus
/// any earlier `ENV` in this same Dockerfile) — same substitution
/// `substitute_vars` already does for `ARG`, reused here because the two
/// problems are identical (expand now, against known values; leave anything
/// unknown untouched). Has to happen HERE, in Rust, and not be left to the
/// exec shell: `sh_export` single-quotes every value it emits, and `$VAR`
/// inside single quotes never expands in `/bin/sh`.
fn expand_env_value(cur_env: &[String], val: &str) -> Result<String> {
    let known: HashMap<String, String> = cur_env
        .iter()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Ok(substitute_vars(val, &known)?)
}

/// `<root>/build-cache` — the layer cache root: `<hash>/diff` per entry, and
/// `mounts/` for the `RUN --mount=type=cache` directories.
pub(crate) fn build_cache_dir() -> PathBuf {
    super::util::state_root().join("build-cache")
}

/// One rolling-hash link: `chain` (the state so far) + `repr` (this
/// instruction, in a stable textual form) → the new chain value.
pub(crate) fn hash_link(chain: &str, repr: &str) -> String {
    let mut h = Sha256::new();
    h.update(chain.as_bytes());
    h.update(b"\n");
    h.update(repr.as_bytes());
    format!("{:x}", h.finalize())
}

/// Content hash of a file/symlink/directory (recursive, sorted, includes
/// filenames) — deliberately hashes BYTES rather than mtime/size, so
/// rewriting a file with identical content is still a cache hit, and any real
/// content change always invalidates, regardless of timestamps.
/// `rel` is `path` relative to the build context; with `ignore`, entries the
/// context's `.dockerignore` excludes are left out of the hash, exactly as
/// they are left out of the copy.
pub(crate) fn hash_path_content(
    path: &Path,
    rel: &str,
    ignore: Option<&DockerIgnore>,
) -> Result<String> {
    let mut h = Sha256::new();
    hash_path_into(path, rel, ignore, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}

fn hash_path_into(
    path: &Path,
    rel: &str,
    ignore: Option<&DockerIgnore>,
    h: &mut Sha256,
) -> Result<()> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("reading {path}", &[("path", &path.display().to_string())])
        ))
    })?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf(
                    "reading symlink {path}",
                    &[("path", &path.display().to_string())],
                )
            ))
        })?;
        h.update(b"symlink:");
        h.update(target.to_string_lossy().as_bytes());
    } else if meta.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .map_err(|e| {
                Error::Invalid(format!(
                    "{}: {e}",
                    super::po::tf("reading {path}", &[("path", &path.display().to_string())])
                ))
            })?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let child = join_rel(rel, &e.file_name().to_string_lossy());
            if ignored(
                ignore,
                &child,
                e.file_type().map(|t| t.is_dir()).unwrap_or(false),
            ) {
                continue;
            }
            h.update(e.file_name().to_string_lossy().as_bytes());
            h.update(b"\0");
            hash_path_into(&e.path(), &child, ignore, h)?;
        }
    } else {
        let mut f = std::fs::File::open(path).map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf("reading {path}", &[("path", &path.display().to_string())])
            ))
        })?;
        let mut buf = [0u8; 1 << 16];
        loop {
            use std::io::Read;
            let n = f.read(&mut buf).map_err(|e| {
                Error::Invalid(format!(
                    "{}: {e}",
                    super::po::tf("reading {path}", &[("path", &path.display().to_string())])
                ))
            })?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
    }
    Ok(())
}

/// Resolves a `../`/absolute component safely: joins `base` only with
/// the "normal" components of `rel` (rejects `..`/root/prefix — never lets it
/// escape from `base`). Same pattern as `safe_rel` in
/// `delonix-oci/src/overlay.rs` (image-layer extraction), applied
/// here to the `COPY` of the Dockerfile/Delonixfile. **Security-audit
/// finding**: without this, `COPY ../../../etc/passwd x` read
/// arbitrary host files into the image, and a `dst` with `..` wrote
/// outside the rootfs — see AGENTS.md.
pub(crate) fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    use std::path::Component;
    let mut out = base.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => {
                return Err(Error::Invalid(super::po::tf(
                    "invalid path in COPY: '{rel}' (escapes the allowed directory)",
                    &[("rel", rel)],
                )))
            }
        }
    }
    Ok(out)
}

/// Resolves `path` to its real, symlink-free location and refuses if that would
/// land outside `canon_base` (already canonicalized). SECURITY: `safe_join` only
/// rejects LEXICAL `..`/absolute components in the REQUESTED path — it says
/// nothing about a symlink already sitting on disk that the lexical path walks
/// through (build context or rootfs from an earlier layer). Two concrete escapes
/// this closes: a build-context entry `creds -> /home/u/.ssh/id_rsa` baking the
/// host's private key into an image via `COPY creds /app/creds`; and a rootfs
/// symlink `/opt/hook -> ../../../../home/u/.bashrc` shipped by a malicious `FROM`
/// image, overwritten by a later `COPY payload /opt/hook`. `path` need not exist
/// yet (the destination side of a COPY usually doesn't) — walks up to the nearest
/// EXISTING ancestor, canonicalizes THAT, and re-appends the non-existent tail
/// (which by definition can't itself be a symlink).
fn confine_to(canon_base: &Path, path: &Path) -> Result<PathBuf> {
    let mut existing: &Path = path;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(canon) => {
                let mut real = canon;
                for t in tail.into_iter().rev() {
                    real.push(t);
                }
                if !real.starts_with(canon_base) {
                    return Err(Error::Invalid(super::po::tf(
                        "'{path}' escapes the allowed directory through a symlink",
                        &[("path", &path.display().to_string())],
                    )));
                }
                return Ok(real);
            }
            Err(_) => {
                let Some(name) = existing.file_name() else {
                    return Err(Error::Invalid(super::po::tf(
                        "invalid path in COPY: '{path}'",
                        &[("path", &path.display().to_string())],
                    )));
                };
                tail.push(name.to_os_string());
                existing = existing.parent().ok_or_else(|| {
                    Error::Invalid(super::po::tf(
                        "invalid path in COPY: '{path}'",
                        &[("path", &path.display().to_string())],
                    ))
                })?;
            }
        }
    }
}

fn canonical_base(p: &Path) -> Result<PathBuf> {
    p.canonicalize().map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("resolving {path}", &[("path", &p.display().to_string())])
        ))
    })
}

/// `COPY` into a stage's work tree.
///
/// The plain copy runs first, as this process. It cannot replace a file the
/// base image gives to another user: since the work tree carries the image's
/// owners, such a file belongs to a subordinate id, and the invoking user is
/// neither its owner nor root over it. Measured with `httpd:2.4-alpine`, whose
/// `htdocs/index.html` belongs to uid 501 — `COPY public …/htdocs` failed with
/// `Permission denied`. So a failed copy is repeated inside the mapped user
/// namespace, where this user is root over the whole range. What it writes
/// there is owned by uid 0 of the namespace, as a `COPY` is in Docker.
/// The `--chmod`/`--chown` of one `COPY`, as written in the Dockerfile and
/// still unresolved — grouped so the copy helpers take one attribute
/// parameter instead of two more positional `Option`s.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CopyAttrs<'a> {
    pub(crate) chmod: Option<u32>,
    pub(crate) chown: Option<&'a str>,
}

fn copy_into_rootfs(
    context: &Path,
    rootfs: &str,
    src: &str,
    dst: &str,
    workdir: &str,
    ignore: Option<&DockerIgnore>,
    attrs: CopyAttrs<'_>,
) -> Result<()> {
    let (chmod, chown) = (attrs.chmod, attrs.chown);
    // **A rootless `--chown` must not be attempted here.** The ids in a
    // `--chown` are the CONTAINER's, and rootless maps them (`0 <own> 1`,
    // then `1 USERNS_UID_BASE …`): container 0 is the invoking user on the
    // host, container 101 is host 100100. A plain `lchown(f, 1000, 1000)` run
    // as uid 1000 therefore does not write container-1000 — it writes the
    // invoking user, which packages back as container 0, and it SUCCEEDS
    // while doing it (chowning a file you own to yourself needs no
    // privilege). That spurious success is the trap: it would never fall
    // through to the retry below, and `--chown=1000:1000` would land as root
    // — measured, before this guard existed. Only inside the mapped user
    // namespace does `lchown` take container ids, so go straight there.
    let wants_chown = chown.is_some_and(|c| !c.is_empty());
    // Resolve the name HERE even when the copy itself is about to be handed
    // to the child: reading the rootfs's `/etc/passwd` needs no privilege,
    // and the child is deliberately silent (the comment below), so a
    // `--chown=typo` resolved only there would surface as the generic
    // namespace message instead of "unknown user 'typo'".
    if let Some(spec) = chown.filter(|_| wants_chown) {
        resolve_chown(Path::new(rootfs), spec)?;
    }
    let direct = if wants_chown && runtime::is_rootless() {
        Err(chown_needs_a_range())
    } else {
        copy_into_rootfs_here(context, rootfs, src, dst, workdir, ignore, attrs)
    };
    let Err(e) = direct else { return Ok(()) };
    let ctx = context.to_string_lossy();
    // The rules are a property of the context: the retry reloads them there
    // rather than carrying them across the re-exec.
    let filtered = if ignore.is_some() { "1" } else { "0" };
    // `--chown` is the reason this retry matters more than it used to: an
    // unprivileged uid cannot `lchown` a file to anyone else, so the direct
    // attempt fails with EPERM and only the mapped user namespace can do it.
    // Empty string means "not given" for both — neither a mode nor an owner
    // spell as the empty string, so there is nothing to confuse it with.
    let mode = chmod.map(|m| format!("{m:o}")).unwrap_or_default();
    let owner = chown.unwrap_or("");
    match runtime::reexec_mapped(&[
        "__copyin", &ctx, rootfs, src, dst, workdir, filtered, &mode, owner,
    ]) {
        Some(true) => Ok(()),
        _ => Err(e),
    }
}

/// The `--chmod`/`--chown` of one `COPY`, resolved against the target rootfs
/// and ready to apply to each entry the copy writes.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CopyPerms {
    mode: Option<u32>,
    owner: Option<(u32, u32)>,
}

impl CopyPerms {
    /// Applies the mode and the owner to one entry the copy just wrote.
    ///
    /// Order matters: the owner goes on LAST. A `chown` by a privileged user
    /// clears setuid/setgid on the file, so doing it after `chmod` would
    /// silently drop the very bits a `--chmod=4755` asked for.
    fn apply(&self, path: &Path, is_symlink: bool) -> Result<()> {
        // A symbolic link has no mode of its own on Linux — `chmod` would
        // follow it and change the target instead, which is the trap
        // `owners::restore_special_mode` already documents. It does have an
        // owner, which `lchown` sets without following.
        if let Some(m) = self.mode.filter(|_| !is_symlink) {
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(m))
                .map_err(|e| Error::Invalid(format!("chmod {:o} {}: {e}", m, path.display())))?;
        }
        if let Some((uid, gid)) = self.owner {
            std::os::unix::fs::lchown(path, Some(uid), Some(gid)).map_err(|e| {
                Error::Invalid(format!("chown {uid}:{gid} {}: {e}", path.display()))
            })?;
        }
        Ok(())
    }
}

/// Resolves a `--chown=<user>[:<group>]` against the TARGET rootfs.
///
/// Names mean what the image being built says they mean, not what the host
/// says: a `--chown=nginx:nginx` is about the `nginx` line in the image's own
/// `/etc/passwd`, and resolving it against the builder's host would hand the
/// files to whatever unrelated account happens to share the name. A name with
/// no entry is an error rather than a fallback to root — handing a file to the
/// wrong owner is exactly the silent wrongness this flag was ignored for.
fn resolve_chown(rootfs: &Path, spec: &str) -> Result<(u32, u32)> {
    let (user, group) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    if user.is_empty() {
        return Err(Error::Invalid(format!("--chown={spec}: empty user")));
    }
    // A numeric id needs no entry to exist — Docker lets `--chown=1000:1000`
    // name a user the image has never heard of, and so does this.
    let (uid, primary_gid) = match user.parse::<u32>() {
        Ok(id) => (id, id),
        Err(_) => lookup_id(rootfs, "etc/passwd", user)
            .ok_or_else(|| Error::Invalid(format!("--chown={spec}: unknown user '{user}'")))?,
    };
    let gid = match group {
        None => primary_gid,
        Some("") => primary_gid,
        Some(g) => match g.parse::<u32>() {
            Ok(id) => id,
            Err(_) => {
                lookup_id(rootfs, "etc/group", g)
                    .ok_or_else(|| Error::Invalid(format!("--chown={spec}: unknown group '{g}'")))?
                    .0
            }
        },
    };
    Ok((uid, gid))
}

/// Looks `name` up in a colon-separated `/etc/passwd`- or `/etc/group`-shaped
/// file inside the rootfs. Returns the id in field 3 and, for `passwd`, the
/// primary group in field 4 (for `group`, field 4 is the member list, and the
/// caller only ever reads the first element of the pair).
fn lookup_id(rootfs: &Path, rel: &str, name: &str) -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(rootfs.join(rel)).ok()?;
    text.lines().find_map(|line| {
        let mut f = line.split(':');
        (f.next()? == name).then_some(())?;
        let _passwd = f.next()?;
        let id = f.next()?.parse().ok()?;
        let secondary = f.next().and_then(|s| s.parse().ok()).unwrap_or(id);
        Some((id, secondary))
    })
}

/// The copy itself, in whatever user namespace the caller is in.
pub(crate) fn copy_into_rootfs_here(
    context: &Path,
    rootfs: &str,
    src: &str,
    dst: &str,
    workdir: &str,
    ignore: Option<&DockerIgnore>,
    attrs: CopyAttrs<'_>,
) -> Result<()> {
    let CopyAttrs { chmod, chown } = attrs;
    let canon_context = canonical_base(context)?;
    let canon_rootfs = canonical_base(Path::new(rootfs))?;
    let perms = CopyPerms {
        mode: chmod,
        owner: chown
            .filter(|s| !s.is_empty())
            .map(|s| resolve_chown(Path::new(rootfs), s))
            .transpose()?,
    };

    let src_path = safe_join(context, src)?;
    let src_path = confine_to(&canon_context, &src_path)?;
    // Docker semantics of the destination: a relative `dst` resolves against the WORKDIR
    // (`COPY x ./` → WORKDIR/x, not the rootfs root); a `dst` ending in `/`
    // (or being a directory) keeps the basename of `src` inside it.
    let dir_dest = dst.ends_with('/') || dst == "." || dst == "./";
    let abs_dst = if dst.starts_with('/') {
        dst.to_string()
    } else {
        format!("{}/{}", workdir.trim_end_matches('/'), dst)
    };
    let mut dst_path = safe_join(Path::new(rootfs), abs_dst.trim_start_matches('/'))?;
    if src_path.is_dir() {
        let dst_path = confine_to(&canon_rootfs, &dst_path)?;
        copy_dir_all(
            &src_path,
            &dst_path,
            &canon_context,
            &canon_rootfs,
            src,
            ignore,
            &perms,
        )
    } else {
        if dir_dest || dst_path.is_dir() {
            if let Some(name) = src_path.file_name() {
                dst_path.push(name);
            }
        }
        let dst_path = confine_to(&canon_rootfs, &dst_path)?;
        if let Some(parent) = dst_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::Invalid(format!("mkdir {}: {e}", parent.display())))?;
        }
        replace_file(&src_path, &dst_path).map_err(|e| {
            Error::Invalid(format!(
                "COPY {} -> {}: {e}",
                src_path.display(),
                dst_path.display()
            ))
        })?;
        perms.apply(&dst_path, false)
    }
}

/// Copies one file over `dst`, REPLACING what is there rather than writing
/// into it. A copy into an existing file keeps that file's owner, so a `COPY`
/// over a file the base image gives to another user would hand the new
/// content to that user; a `COPY` makes the file root's, as in Docker.
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(dst).is_ok_and(|m| !m.is_dir()) {
        // Best-effort: where it cannot be removed, the copy below reports why.
        let _ = std::fs::remove_file(dst);
    }
    std::fs::copy(src, dst).map(|_| ())
}

/// Joins a context-relative path and a child name (`"."`/`""` is the root).
fn join_rel(rel: &str, name: &str) -> String {
    let base = rel.trim_end_matches('/');
    if base.is_empty() || base == "." {
        name.to_string()
    } else {
        format!("{base}/{name}")
    }
}

/// Should the walk leave `rel` out? An excluded directory is still walked
/// when a `!` rule can re-include something inside it — and only then.
fn ignored(ignore: Option<&DockerIgnore>, rel: &str, is_dir: bool) -> bool {
    match ignore {
        Some(ig) if ig.is_excluded(rel) => !(is_dir && ig.may_reinclude_under(rel)),
        _ => false,
    }
}

/// `perms` is applied to each entry this writes, and deliberately NOT to `dst`
/// itself: the destination directory of a `COPY dir/ /target/` is not one of
/// the copied entries, and it frequently already exists in the base image
/// (`/docker-entrypoint.d/`, `/app`). Re-moding it would change a directory
/// the instruction never mentioned. A subdirectory reached by the recursion
/// below IS a copied entry, and is re-moded by its caller.
fn copy_dir_all(
    src: &Path,
    dst: &Path,
    canon_context: &Path,
    canon_rootfs: &Path,
    rel: &str,
    ignore: Option<&DockerIgnore>,
    perms: &CopyPerms,
) -> Result<()> {
    std::fs::create_dir_all(dst)
        .map_err(|e| Error::Invalid(format!("mkdir {}: {e}", dst.display())))?;
    for entry in
        std::fs::read_dir(src).map_err(|e| Error::Invalid(format!("ler {}: {e}", src.display())))?
    {
        let entry = entry.map_err(|e| Error::Invalid(e.to_string()))?;
        let ty = entry
            .file_type()
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let child = join_rel(rel, &entry.file_name().to_string_lossy());
        if ignored(ignore, &child, ty.is_dir()) {
            continue;
        }
        // A symlink inside a copied tree is copied AS A LINK, like Docker does,
        // never followed: following made a link to a directory fail the whole
        // COPY (a pnpm `node_modules` is built of them, so `COPY --from=build
        // /app/node_modules` could not work), and turned an absolute link in a
        // stage's rootfs into a read of the HOST path it names. The link is
        // not dereferenced here, so nothing outside the tree is read; a later
        // step that writes through it is still confined by `confine_to`.
        if ty.is_symlink() {
            let link =
                std::fs::read_link(entry.path()).map_err(|e| Error::Invalid(e.to_string()))?;
            let target = dst.join(entry.file_name());
            match std::fs::symlink_metadata(&target) {
                Ok(m) if m.is_dir() => {
                    return Err(Error::Invalid(super::po::tf(
                        "COPY: cannot replace the directory {path} with a symbolic link",
                        &[("path", &target.display().to_string())],
                    )))
                }
                Ok(_) => {
                    std::fs::remove_file(&target).map_err(|e| Error::Invalid(e.to_string()))?
                }
                Err(_) => {}
            }
            std::os::unix::fs::symlink(&link, &target)
                .map_err(|e| Error::Invalid(format!("symlink {}: {e}", target.display())))?;
            perms.apply(&target, true)?;
            continue;
        }
        let entry_path = confine_to(canon_context, &entry.path())?;
        let target = confine_to(canon_rootfs, &dst.join(entry.file_name()))?;
        if ty.is_dir() {
            copy_dir_all(
                &entry_path,
                &target,
                canon_context,
                canon_rootfs,
                &child,
                ignore,
                perms,
            )?;
            // After the recursion, never before: a `--chmod=644` on the
            // directory would strip its `x` bit and the writes into it would
            // then fail with EACCES.
            perms.apply(&target, false)?;
        } else {
            replace_file(&entry_path, &target).map_err(|e| Error::Invalid(e.to_string()))?;
            perms.apply(&target, false)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{end_step_processes, is_own_pid_ns, is_zombie, pid_ns_of, processes_in_pid_ns};

    /// The build's work container gets the engine's slice, not the quarter-share
    /// a workload gets. With `Container::new`'s default every `RUN` ran on ONE
    /// core of a 22-thread host, and `cargo` compiled 4-5× slower than on the
    /// host (126 s against 25 s for the same crate, measured 2026-12-10).
    #[test]
    fn the_work_container_gets_the_slice_not_a_workload_share() {
        let c = super::work_container("0123456789abcdef", "rust:1.90", true);
        assert_eq!(c.cpus, super::runtime::build_cpus());
        let build: f64 = c.cpus.parse().unwrap();
        let workload: f64 = super::runtime::default_cpus().parse().unwrap();
        assert!(
            build >= workload,
            "build {build} cores is below a workload's {workload}"
        );
    }

    /// A stage's line starts with its `AS` name, else the image without its
    /// registry path, cut by characters so an accented name cannot panic.
    #[test]
    fn a_stage_is_labelled_by_name_then_by_image() {
        assert_eq!(super::stage_label(Some("build"), "rust:1.90"), "build");
        assert_eq!(
            super::stage_label(None, "gcr.io/distroless/cc-debian12:nonroot"),
            "cc-debian12:nonroot"
        );
        let long = "ç".repeat(40);
        let got = super::stage_label(Some(&long), "x");
        assert_eq!(got.chars().count(), 29, "28 characters and the ellipsis");
        assert!(got.ends_with('…'));
    }

    /// The fold's reader drains what a `RUN` wrote and `close` returns once the
    /// writer is gone. A reader still waiting at that point would hang the
    /// build after every step.
    #[test]
    fn the_run_fold_drains_and_closes() {
        use std::os::fd::{AsFd, OwnedFd};
        let fold = super::RunFold::open().expect("pipe");
        let out: OwnedFd = fold.write.as_fd().try_clone_to_owned().unwrap();
        let st = std::process::Command::new("sh")
            .args(["-c", "printf 'one\\ntwo\\r2b\\n'; echo three >&2"])
            .stdout(std::process::Stdio::from(out.try_clone().unwrap()))
            .stderr(std::process::Stdio::from(out))
            .status()
            .unwrap();
        assert!(st.success());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            fold.close();
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("RunFold::close did not return after the writer exited");
    }

    /// An unhashable COPY source never matches a cached step.
    #[test]
    fn an_unhashable_copy_source_never_hits_the_cache() {
        let a = super::unhashable_source_key();
        let b = super::unhashable_source_key();
        assert_ne!(a, b);
        assert_ne!(a, "unreadable");
    }
    /// H26: a process a `RUN` left behind ends with the step.
    #[test]
    fn a_step_ends_its_background_processes_and_leaves_init() {
        // A child in its own pid namespace stands in for the work container:
        // `unshare -rpf` makes it PID 1 of a new pidns, like the container's
        // `sleep infinity`, and it starts a background process there.
        let Ok(mut child) = std::process::Command::new("unshare")
            .args([
                "-rpf",
                "--mount-proc",
                "sh",
                "-c",
                "sleep 300 & exec sleep 300",
            ])
            .spawn()
        else {
            eprintln!("skipped: unshare is not available");
            return;
        };
        // `unshare -f` forks: the namespace's init is the child's child.
        let mut init = None;
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            init = std::fs::read_to_string(format!(
                "/proc/{}/task/{}/children",
                child.id(),
                child.id()
            ))
            .ok()
            .and_then(|c| c.split_whitespace().next()?.parse::<i32>().ok());
            if let Some(i) = init {
                if pid_ns_of(i) != pid_ns_of(child.id() as i32)
                    && processes_in_pid_ns(&pid_ns_of(i).unwrap(), i).len() == 1
                {
                    break;
                }
            }
        }
        let Some(init) = init.filter(|i| pid_ns_of(*i) != pid_ns_of(child.id() as i32)) else {
            let _ = child.kill();
            eprintln!("skipped: no unprivileged pid namespace here");
            return;
        };
        let ns = pid_ns_of(init).unwrap();
        assert_eq!(
            processes_in_pid_ns(&ns, init).len(),
            1,
            "the background sleep"
        );
        end_step_processes(init).unwrap();
        assert!(
            processes_in_pid_ns(&ns, init).is_empty(),
            "the background process survived"
        );
        assert!(!is_zombie(init), "init must be left alone");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// The work container's own keep-alive survives a step's end. Run by dash —
    /// Debian's `/bin/sh`, which does not exec the last command of `-c` — a
    /// keep-alive without `exec` left `sleep` as a child of the shell init;
    /// `end_step_processes` killed it, the shell exited 137, and every build on
    /// a Debian base failed at its second uncached `RUN` with `open ns: ENOENT`.
    #[test]
    fn the_keep_alive_is_init_and_outlives_a_steps_end() {
        if !std::process::Command::new("dash")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success())
        {
            eprintln!("skipped: dash is not available");
            return;
        }
        // Killed (and reaped) on every exit from this test, a failed assertion
        // included: the keep-alive never exits on its own, and `--kill-child`
        // takes it down with `unshare`. Its stdio is not the test binary's, or
        // a leftover would hold the harness's pipe open and hang `cargo test`.
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let Ok(child) = std::process::Command::new("unshare")
            .args([
                "-rpf",
                "--kill-child",
                "--mount-proc",
                "dash",
                "-c",
                super::WORK_INIT,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("skipped: unshare is not available");
            return;
        };
        let child = KillOnDrop(child);
        let unshare = child.0.id() as i32;
        let comm = |pid: i32| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .map(|c| c.trim().to_string())
                .unwrap_or_default()
        };
        // `unshare -f` forks: the namespace's init is the child's child. Wait
        // until the shell has settled: `sleep` as init (exec'd), or dash as
        // init with its `sleep` child (not exec'd).
        let mut init = None;
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let candidate =
                std::fs::read_to_string(format!("/proc/{unshare}/task/{unshare}/children"))
                    .ok()
                    .and_then(|c| c.split_whitespace().next()?.parse::<i32>().ok())
                    .filter(|i| pid_ns_of(*i) != pid_ns_of(unshare));
            if let Some(i) = candidate {
                let settled = comm(i) == "sleep"
                    || pid_ns_of(i).is_some_and(|ns| processes_in_pid_ns(&ns, i).len() == 1);
                if settled {
                    init = Some(i);
                    break;
                }
            }
        }
        let Some(init) = init else {
            eprintln!("skipped: no unprivileged pid namespace here");
            return;
        };
        end_step_processes(init).unwrap();
        // A shell init whose child was killed takes a moment to exit.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !is_zombie(init),
            "a step's end must not end the work container"
        );
        assert_eq!(comm(init), "sleep", "the keep-alive must be init itself");
        drop(child);
    }

    #[test]
    fn the_hosts_pid_namespace_is_never_a_steps() {
        // `end_step_processes` stands down when the work container shares this
        // process's pid namespace — "every process in it" would be the host's.
        let own = pid_ns_of(std::process::id() as i32).unwrap();
        assert!(is_own_pid_ns(&own));
        assert!(!is_own_pid_ns(std::ffi::OsStr::new("pid:[1]")));
    }

    use super::{
        build_cache_dir, cache_mount_dir, confine_to, default_build_file, expand_env_value,
        parse_build_secrets, parse_platform, safe_join, sh_export, valid_secret_id,
    };

    /// The work container's spawn specification, built from a `Launch`: detached,
    /// the caller's user namespace, no mounts, no log, and the network
    /// `--network` names.
    #[test]
    fn the_work_container_spec_follows_the_build_network() {
        use super::{BuildNet, WorkUplink};
        for rootless in [true, false] {
            for net in [BuildNet::Default, BuildNet::Host, BuildNet::None] {
                let c = super::work_container("0123456789abcdef", "alpine", rootless);
                let uplink = WorkUplink::of(net, rootless);
                let ip = (uplink == WorkUplink::Rootful).then(|| "10.88.0.9".to_string());
                let launch = super::work_launch("/r", net, uplink, ip);
                // The same addresses `with_host_workload` hands the runtime.
                let a = delonix_sdn::run_network::launch_addresses(&launch);
                let hook = |_: i32| Ok(());
                let spec =
                    delonix_linux::launch_spec::run_spec(&c, &launch, a.dns, a.hosts_ip, &hook);
                let what = format!("{net:?}, rootless={rootless}");
                assert!(spec.detach);
                assert_eq!(spec.userns, rootless);
                assert!(!spec.inherit_userns);
                assert!(spec.mounts.is_empty());
                assert!(spec.log_path.is_none());
                assert!(spec.dns_config.is_none());
                assert!(spec.pod_infra_pid.is_none());
                assert!(!spec.host_pid && !spec.host_ipc && !spec.log_cri);
                assert!(spec.apparmor.is_none() && spec.selinux.is_none());
                assert!(spec.run_uid.is_none() && spec.run_gid.is_none());
                match (net, rootless) {
                    (BuildNet::Default, true) => {
                        assert!(spec.new_netns, "{what}: a netns of its own");
                        assert!(spec.on_started.is_some(), "{what}: the slirp uplink");
                        assert_eq!(spec.dns.as_deref(), Some(delonix_sdn::SLIRP_DNS), "{what}");
                        assert_eq!(
                            spec.hosts_ip.as_deref(),
                            Some(delonix_sdn::SLIRP_IP),
                            "{what}"
                        );
                    }
                    (BuildNet::Default, false) => {
                        assert!(spec.new_netns, "{what}: a netns of its own");
                        assert!(spec.on_started.is_some(), "{what}: the veth uplink");
                        assert!(
                            spec.dns.is_none(),
                            "{what}: the host's resolver, through the NAT"
                        );
                        assert_eq!(spec.hosts_ip.as_deref(), Some("10.88.0.9"), "{what}");
                    }
                    (BuildNet::Host, _) => {
                        assert!(!spec.new_netns, "{what}: the host's netns, only when asked");
                        assert!(spec.on_started.is_none(), "{what}");
                        assert!(spec.dns.is_none() && spec.hosts_ip.is_none(), "{what}");
                    }
                    (BuildNet::None, _) => {
                        assert!(spec.new_netns, "{what}: loopback only");
                        assert!(spec.on_started.is_none(), "{what}: no uplink");
                        assert!(spec.dns.is_none() && spec.hosts_ip.is_none(), "{what}");
                    }
                }
            }
        }
    }

    /// `default` is what a build gets when `--network` is not given, and the
    /// three values map one to one.
    #[test]
    fn the_build_network_defaults_to_an_isolated_netns() {
        use super::BuildNet;
        let cmd = <super::BuildArgs as clap::Args>::augment_args(clap::Command::new("build"));
        let flag = cmd
            .get_arguments()
            .find(|a| a.get_id() == "network")
            .map(|a| a.get_default_values().to_vec())
            .unwrap();
        assert_eq!(flag, ["default"]);
        assert_eq!(BuildNet::parse("default"), BuildNet::Default);
        assert_eq!(BuildNet::parse("host"), BuildNet::Host);
        assert_eq!(BuildNet::parse("none"), BuildNet::None);
        assert_eq!(BuildNet::Default.record_mode(), "private");
    }

    #[test]
    fn build_starts_its_work_container_only_through_the_host_workload() {
        let src = include_str!("build.rs");
        for pattern in [concat!("RunSpec", " {"), concat!("create", "_with(")] {
            assert_eq!(
                src.matches(pattern).count(),
                0,
                "build.rs has `{pattern}` — start the work container through `with_host_workload`"
            );
        }
    }
    use std::path::Path;

    /// Regression: `ENV PATH=/app/.venv/bin:$PATH` — one of the most common
    /// Dockerfile idioms — was carried forward LITERALLY (the `$PATH` token
    /// itself, not its value), because nothing ever expanded an `ENV`'s value
    /// against the environment accumulated so far. Found live: the `python`
    /// template's own Delonixfile does exactly this, and it dropped
    /// `/usr/local/bin` from `PATH` entirely — `pip install` failed with
    /// "pip: not found" on an image where pip was right there.
    #[test]
    fn expand_env_value_substitutes_path_with_base_image_value() {
        let base_env = vec!["PATH=/usr/local/bin:/usr/bin:/bin".to_string()];
        assert_eq!(
            expand_env_value(&base_env, "/app/.venv/bin:$PATH").unwrap(),
            "/app/.venv/bin:/usr/local/bin:/usr/bin:/bin"
        );
    }

    /// A later `ENV` sees the value of an EARLIER `ENV` in the same
    /// Dockerfile, not just what the base image shipped — the chain has to
    /// keep expanding forward, not just once against the base.
    #[test]
    fn expand_env_value_sees_an_earlier_env_in_the_same_file() {
        let cur_env = vec!["APP_HOME=/app".to_string()];
        assert_eq!(
            expand_env_value(&cur_env, "${APP_HOME}/.venv/bin").unwrap(),
            "/app/.venv/bin"
        );
    }

    /// A reference to a variable that was never set stays untouched — same
    /// "leave unknown alone" rule `substitute_vars` already has for `ARG`.
    #[test]
    fn expand_env_value_leaves_unknown_variable_untouched() {
        assert_eq!(
            expand_env_value(&[], "$UNKNOWN/bin").unwrap(),
            "$UNKNOWN/bin"
        );
    }

    /// Same ceiling as `ARG` (`delonix_oci::build::substitute_vars`), reached
    /// through the OTHER caller — a chain of `ENV` lines in a Delonixfile
    /// each doubling the previous one is refused instead of exhausting
    /// memory during a real `delonix build`. Stops at the first `Err` rather
    /// than at a fixed iteration count: exactly which doubling crosses the
    /// 1 MiB ceiling is an implementation detail of the constant, not of
    /// this test.
    #[test]
    fn expand_env_value_is_refused_past_the_substitution_ceiling() {
        let mut cur_env = vec!["V0=x".to_string()];
        for i in 1..40 {
            let prev = i - 1;
            match expand_env_value(&cur_env, &format!("${{V{prev}}}${{V{prev}}}")) {
                Ok(val) => cur_env.push(format!("V{i}={val}")),
                Err(e) => {
                    assert!(e.to_string().contains("too large"), "{e}");
                    return;
                }
            }
        }
        panic!("40 doublings never crossed the substitution ceiling");
    }

    #[test]
    fn valid_secret_id_accepts_charset_and_rejects_the_rest() {
        assert!(valid_secret_id("npm_token-1.x"));
        assert!(!valid_secret_id(""));
        assert!(!valid_secret_id("../etc/passwd"));
        assert!(!valid_secret_id("has space"));
    }

    #[test]
    fn cache_mount_dir_is_deterministic_and_never_echoes_the_id_as_a_path_component() {
        let a = cache_mount_dir("/root/.cache/pip");
        let b = cache_mount_dir("/root/.cache/pip");
        assert_eq!(a, b, "same id has to resolve to the same directory");
        let c = cache_mount_dir("../../etc/passwd");
        assert_ne!(a, c);
        // The path-traversal id never survives as a literal path segment —
        // it is hashed away, which is the whole point.
        assert!(!c.to_string_lossy().contains(".."));
        assert!(a.starts_with(build_cache_dir().join("mounts")));
    }

    #[test]
    fn parse_build_secrets_reads_id_and_src_and_rejects_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("secret");
        std::fs::write(&secret, b"hunter2").unwrap();
        let raw = vec![format!("id=npm,src={}", secret.display())];
        let secrets = parse_build_secrets(&raw).unwrap();
        assert_eq!(secrets.get("npm"), Some(&secret));

        assert!(parse_build_secrets(&["id=x,src=/does/not/exist".to_string()]).is_err());
        assert!(parse_build_secrets(&["src=/tmp".to_string()]).is_err()); // missing id=
        assert!(parse_build_secrets(&["id=bad id,src=/tmp".to_string()]).is_err());
    }

    #[test]
    fn parse_platform_accepts_linux_and_rejects_other_os() {
        assert_eq!(parse_platform("linux/arm64").unwrap(), "arm64");
        assert!(parse_platform("windows/amd64").is_err());
        assert!(parse_platform("linux").is_err()); // no '/'
        assert!(parse_platform("linux/").is_err()); // empty arch
    }

    #[test]
    fn sh_export_quotes_value_with_spaces() {
        // Regression: `PHPIZE_DEPS` (php/frankenphp image) has spaces — without quotes
        // the shell treated `dpkg-dev` as a name to export and the WHOLE RUN failed
        // ("export: dpkg-dev: bad variable name").
        assert_eq!(
            sh_export("PHPIZE_DEPS=autoconf dpkg-dev file g++"),
            "export PHPIZE_DEPS='autoconf dpkg-dev file g++'; "
        );
        // Without spaces it stays correct.
        assert_eq!(sh_export("PATH=/usr/bin"), "export PATH='/usr/bin'; ");
        // A literal single-quote in the value is escaped (close/escape/reopen).
        assert_eq!(sh_export("MSG=it's ok"), "export MSG='it'\\''s ok'; ");
        // `=` in the value (e.g. base64) only splits on the first one.
        assert_eq!(sh_export("K=a=b=c"), "export K='a=b=c'; ");
    }

    #[test]
    fn safe_join_accepts_normal_path() {
        let base = Path::new("/tmp/context");
        assert_eq!(
            safe_join(base, "src/app.txt").unwrap(),
            base.join("src/app.txt")
        );
    }

    fn stage_on(fs: super::StageFs) -> super::StageResult {
        super::StageResult {
            id: "x".into(),
            fs,
            cmd: vec![],
            entrypoint: vec![],
            env: vec![],
            workdir: "/".into(),
            user: String::new(),
            chain_hash: String::new(),
            image: None,
        }
    }

    /// A `COPY --from` path that climbs out of the stage is refused before it
    /// is hashed, whichever way the stage's tree is kept; a good one reads from
    /// the stage's tree, relative to its root.
    #[test]
    fn copy_from_a_stage_cannot_hash_outside_its_rootfs() {
        let no_image_sources = std::collections::HashMap::new();
        let from = Some("s".to_string());
        let ctx = Path::new("/ctx");
        for fs in [
            super::StageFs::Mounted("/stage/rootfs".into()),
            super::StageFs::Layered(super::Layers::default()),
        ] {
            let stages = std::collections::HashMap::from([("s".to_string(), stage_on(fs))]);
            assert!(super::resolve_copy_source(
                ctx,
                &stages,
                &no_image_sources,
                "../../etc/shadow",
                &from
            )
            .is_err());
            let (root, rel) =
                super::resolve_copy_source(ctx, &stages, &no_image_sources, "/app/bin", &from)
                    .unwrap();
            assert_eq!(rel, "app/bin");
            match (&stages["s"].fs, root) {
                (super::StageFs::Mounted(_), super::CopyRoot::Host(r)) => {
                    assert_eq!(r, Path::new("/stage/rootfs"))
                }
                (super::StageFs::Layered(_), super::CopyRoot::Layers(_)) => {}
                _ => panic!("a stage's source must be read the way its tree is kept"),
            }
        }
    }

    #[test]
    fn safe_join_rejects_dot_dot() {
        let base = Path::new("/tmp/rootfs");
        assert!(safe_join(base, "../../../etc/passwd").is_err());
        assert!(safe_join(base, "a/../../b").is_err());
    }

    #[test]
    fn safe_join_rejects_absolute() {
        // an absolute `dst` must NOT replace `base` (that was the risk before the fix:
        // `Path::join` with an absolute component ignores `base` entirely).
        let base = Path::new("/tmp/rootfs");
        assert!(safe_join(base, "/etc/passwd").is_err());
    }

    #[test]
    fn confine_to_rejects_symlink_escaping_the_base() {
        // Regression for the audit finding: `safe_join` only rejects lexical `..` in
        // the REQUESTED path — a symlink already on disk (planted by an earlier
        // build-context entry or a malicious `FROM` image layer) could still walk
        // out. `confine_to` must catch it even though the requested relative path
        // itself never contained `..`.
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"top secret").unwrap();
        std::os::unix::fs::symlink(&outside, base.join("escape")).unwrap();

        let canon_base = base.canonicalize().unwrap();
        // Existing target reached via the symlink: rejected.
        assert!(confine_to(&canon_base, &base.join("escape/secret")).is_err());
        // Non-existent target reached via the symlink (the COPY destination case,
        // where the final component doesn't exist yet): still rejected — the walk
        // up the ancestor chain hits `escape` (which DOES exist and resolves
        // outside `base`) before it ever reaches a real filesystem boundary.
        assert!(confine_to(&canon_base, &base.join("escape/not-yet-created")).is_err());
        // A normal, non-symlinked path stays accepted.
        assert!(confine_to(&canon_base, &base.join("plain/not-yet-created")).is_ok());
    }

    #[test]
    fn prefers_delonixfile_when_it_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("Dockerfile"), "FROM alpine\n").unwrap();
        std::fs::write(dir.join("Delonixfile"), "FROM alpine\n").unwrap();
        assert_eq!(default_build_file(dir), dir.join("Delonixfile"));
    }

    #[test]
    fn falls_back_to_dockerfile_without_delonixfile() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("Dockerfile"), "FROM alpine\n").unwrap();
        assert_eq!(default_build_file(dir), dir.join("Dockerfile"));
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    /// Instructions that TOUCH the rootfs open a step; those that only change
    /// in-memory state don't. A step per `ENV` would be a flash of chrome over
    /// instant work — the same argument that gave rise to `step_after`.
    #[test]
    fn only_instructions_with_work_open_a_step() {
        assert!(step_title(&Step::Env {
            key: "A".into(),
            val: "1".into()
        })
        .is_none());
        assert!(step_title(&Step::Workdir("/app".into())).is_none());
        assert_eq!(
            step_title(&Step::Copy {
                src: "a.txt".into(),
                dst: "/app/".into(),
                from: None,
                chmod: None,
                chown: None,
            })
            .as_deref(),
            Some("COPY a.txt /app/")
        );
        assert_eq!(
            step_title(&Step::Copy {
                src: "bin".into(),
                dst: "/usr/bin".into(),
                from: Some("builder".into()),
                chmod: None,
                chown: None,
            })
            .as_deref(),
            Some("COPY --from=builder bin /usr/bin")
        );
    }

    /// **The cut is by CHARACTERS, not bytes.**
    ///
    /// A `COPY` with accents in the path — `configuração/`, in a Portuguese repo
    /// — would panic slicing by byte index if that fell in the middle of a
    /// multi-byte character. It's the same trap the security audit found in the
    /// TrueNAS client's HTTP response summary, and the reason this test uses a
    /// title made only of accented characters.
    #[test]
    fn a_long_title_with_accents_truncates_without_panicking() {
        let long_title = "ção".repeat(40); // 120 chars, 200 bytes
        let t = step_title(&Step::Workdir(long_title.clone()));
        assert!(t.is_none(), "WORKDIR does not open a step");
        let t = step_title(&Step::Copy {
            src: long_title.clone(),
            dst: "/x".into(),
            from: None,
            chmod: None,
            chown: None,
        })
        .expect("COPY opens a step");
        assert!(t.chars().count() <= 61, "cut to 60 + ellipsis: {t}");
        assert!(t.ends_with('…'), "the cut has to be visible: {t}");
    }

    /// A `RUN` continued with `\` keeps each continuation's indentation in its
    /// command line. Seen live on the `rust` template: `--quiet      && { cargo
    /// buil…` filled the line with blanks instead of the instruction.
    #[test]
    fn a_continued_run_reads_with_single_spaces() {
        let t = step_title(&Step::Run(RunStep {
            // Built, not written: a literal with the run of blanks is what the
            // `architecture` test refuses in a message.
            cmdline: format!("cargo clean -p x --quiet{}&& cp a b", " ".repeat(6)),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(t, "RUN cargo clean -p x --quiet && cp a b");
    }
}

#[cfg(test)]
mod dockerignore_tests {
    use super::{copy_into_rootfs, hash_path_content, DockerIgnore};
    use std::fs;

    /// A context with a secret, a dependency tree and the code, plus the
    /// `.dockerignore` that names the first two.
    fn context() -> tempfile::TempDir {
        let ctx = tempfile::tempdir().unwrap();
        let root = ctx.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("src/app.ts"), "export {}\n").unwrap();
        fs::write(root.join(".env"), "TOKEN=secret\n").unwrap();
        fs::write(root.join(".env.example"), "TOKEN=\n").unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "x\n").unwrap();
        // The exception is the case that used to leave `node_modules/` behind
        // as an empty skeleton.
        fs::write(
            root.join(".dockerignore"),
            "node_modules\n.env\n.env.*\n!.env.example\n",
        )
        .unwrap();
        ctx
    }

    /// `COPY . .` used to take the whole context into the layer, `.env`
    /// included, whatever the `.dockerignore` next to it said.
    #[test]
    fn copy_of_the_context_leaves_out_what_dockerignore_names() {
        let ctx = context();
        let rootfs = tempfile::tempdir().unwrap();
        let ig = DockerIgnore::load(ctx.path());
        copy_into_rootfs(
            ctx.path(),
            rootfs.path().to_str().unwrap(),
            ".",
            "/app/",
            "/",
            Some(&ig),
            super::CopyAttrs::default(),
        )
        .unwrap();
        let app = rootfs.path().join("app");
        assert!(app.join("src/app.ts").exists());
        assert!(app.join(".env.example").exists());
        assert!(!app.join(".env").exists(), "the secret reached the layer");
        assert!(!app.join("node_modules").exists());
        // Without a filter (`COPY --from`), nothing is left out.
        let rootfs2 = tempfile::tempdir().unwrap();
        copy_into_rootfs(
            ctx.path(),
            rootfs2.path().to_str().unwrap(),
            ".",
            "/app/",
            "/",
            None,
            super::CopyAttrs::default(),
        )
        .unwrap();
        assert!(rootfs2.path().join("app/.env").exists());
    }

    /// A link inside a copied tree arrives as a link. Before, a link to a
    /// directory failed the COPY ("neither a regular file nor a symlink to a
    /// regular file") — the shape of every pnpm `node_modules`.
    #[test]
    fn a_symlink_inside_a_copied_tree_is_copied_as_a_link() {
        let ctx = tempfile::tempdir().unwrap();
        let root = ctx.path();
        fs::create_dir_all(root.join("nm/.store/pkg")).unwrap();
        fs::write(root.join("nm/.store/pkg/index.js"), "x\n").unwrap();
        std::os::unix::fs::symlink(".store/pkg", root.join("nm/pkg")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", root.join("nm/abs")).unwrap();
        let rootfs = tempfile::tempdir().unwrap();
        copy_into_rootfs(
            root,
            rootfs.path().to_str().unwrap(),
            "nm",
            "/app/nm",
            "/",
            None,
            super::CopyAttrs::default(),
        )
        .unwrap();
        let out = rootfs.path().join("app/nm");
        assert_eq!(
            fs::read_link(out.join("pkg")).unwrap().to_str(),
            Some(".store/pkg")
        );
        assert_eq!(fs::read_to_string(out.join("pkg/index.js")).unwrap(), "x\n");
        // An absolute link is kept as written, not resolved against the host.
        assert_eq!(
            fs::read_link(out.join("abs")).unwrap().to_str(),
            Some("/etc/hostname")
        );
    }

    /// **`--chmod` has to land on the file, not just parse.**
    ///
    /// Accepting the flag and dropping it would turn the loud DX-1407 into a
    /// silent wrong permission — an entrypoint copied without `+x`, failing at
    /// container start instead of at build. The mode of the SOURCE is
    /// deliberately 0600 here so a pass cannot come from `cp` preserving it.
    #[test]
    fn chmod_sets_the_mode_of_what_the_copy_writes() {
        use std::os::unix::fs::PermissionsExt;
        let ctx = tempfile::tempdir().unwrap();
        fs::create_dir_all(ctx.path().join("deploy/inner")).unwrap();
        fs::write(ctx.path().join("deploy/entrypoint.sh"), "#!/bin/sh\n").unwrap();
        fs::write(ctx.path().join("deploy/inner/x"), "x\n").unwrap();
        for f in ["deploy/entrypoint.sh", "deploy/inner/x"] {
            fs::set_permissions(ctx.path().join(f), PermissionsExt::from_mode(0o600)).unwrap();
        }
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;

        // One file to one file — the shape of the measured failure.
        let rootfs = tempfile::tempdir().unwrap();
        fs::create_dir_all(rootfs.path().join("docker-entrypoint.d")).unwrap();
        copy_into_rootfs(
            ctx.path(),
            rootfs.path().to_str().unwrap(),
            "deploy/entrypoint.sh",
            "/docker-entrypoint.d/40-cfg.sh",
            "/",
            None,
            super::CopyAttrs {
                chmod: Some(0o755),
                chown: None,
            },
        )
        .unwrap();
        assert_eq!(
            mode(&rootfs.path().join("docker-entrypoint.d/40-cfg.sh")),
            0o755
        );

        // A tree: every entry written gets the mode, including a nested
        // directory — but NOT the destination directory, which already
        // existed and is not one of the copied entries.
        let rootfs2 = tempfile::tempdir().unwrap();
        let dest = rootfs2.path().join("app");
        fs::create_dir_all(&dest).unwrap();
        fs::set_permissions(&dest, PermissionsExt::from_mode(0o700)).unwrap();
        copy_into_rootfs(
            ctx.path(),
            rootfs2.path().to_str().unwrap(),
            "deploy",
            "/app/",
            "/",
            None,
            super::CopyAttrs {
                chmod: Some(0o755),
                chown: None,
            },
        )
        .unwrap();
        assert_eq!(mode(&dest.join("entrypoint.sh")), 0o755);
        assert_eq!(mode(&dest.join("inner")), 0o755, "a copied subdirectory");
        assert_eq!(mode(&dest.join("inner/x")), 0o755);
        assert_eq!(mode(&dest), 0o700, "the destination itself is untouched");

        // No flag, no re-moding: the old behaviour is exactly preserved.
        let rootfs3 = tempfile::tempdir().unwrap();
        copy_into_rootfs(
            ctx.path(),
            rootfs3.path().to_str().unwrap(),
            "deploy/entrypoint.sh",
            "/e.sh",
            "/",
            None,
            super::CopyAttrs::default(),
        )
        .unwrap();
        assert_eq!(mode(&rootfs3.path().join("e.sh")), 0o600);
    }

    /// `--chown=nginx` means the `nginx` of the IMAGE being built. Resolving
    /// it against the builder's host would hand the files to whatever
    /// unrelated account happens to share the name.
    #[test]
    fn chown_resolves_names_against_the_target_rootfs() {
        let rootfs = tempfile::tempdir().unwrap();
        fs::create_dir_all(rootfs.path().join("etc")).unwrap();
        fs::write(
            rootfs.path().join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\nnginx:x:101:103:nginx:/:/sbin/nologin\n",
        )
        .unwrap();
        fs::write(
            rootfs.path().join("etc/group"),
            "root:x:0:\nstaff:x:50:\nnginx:x:103:\n",
        )
        .unwrap();
        let r = |s: &str| super::resolve_chown(rootfs.path(), s);

        // A bare user takes its PRIMARY group from passwd (103), not its uid.
        assert_eq!(r("nginx").unwrap(), (101, 103));
        assert_eq!(r("nginx:staff").unwrap(), (101, 50));
        // Numeric ids need no entry to exist, as in Docker; a bare numeric
        // user takes the same number for its group.
        assert_eq!(r("1000").unwrap(), (1000, 1000));
        assert_eq!(r("1000:2000").unwrap(), (1000, 2000));
        assert_eq!(r("nginx:1").unwrap(), (101, 1));
        // An unknown name is an error, never a silent fallback to root — the
        // wrong owner is the failure mode this flag was ignored for.
        for bad in ["ghost", "nginx:ghosts", ""] {
            let e = r(bad).unwrap_err().to_string();
            assert!(e.contains("--chown"), "{bad}: {e}");
        }
        assert!(r("ghost").unwrap_err().to_string().contains("ghost"));
    }

    /// An ignored file is never copied, so editing it must not invalidate the
    /// build cache — and editing a copied one still must.
    #[test]
    fn an_ignored_file_does_not_move_the_cache_key() {
        let ctx = context();
        let ig = DockerIgnore::load(ctx.path());
        let key = || hash_path_content(ctx.path(), ".", Some(&ig)).unwrap();
        let before = key();
        fs::write(ctx.path().join(".env"), "TOKEN=rotated\n").unwrap();
        assert_eq!(before, key());
        fs::write(ctx.path().join("src/app.ts"), "export const x = 1\n").unwrap();
        assert_ne!(before, key());
    }
}
