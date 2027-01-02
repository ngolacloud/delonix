//! `delonix image` — pull/ls/rm/export.

use super::kinds as k;
use std::path::PathBuf;

use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;
use delonix_model::{Error, Result};
use delonix_oci::ImageStore;
use oci_spec::runtime::{
    get_default_maskedpaths, get_default_mounts, get_default_namespaces,
    get_default_readonly_paths, Arch, Capability, LinuxBuilder, LinuxCapabilitiesBuilder,
    LinuxIdMappingBuilder, LinuxNamespaceBuilder, LinuxNamespaceType, LinuxSeccompAction,
    LinuxSeccompBuilder, LinuxSyscallBuilder, ProcessBuilder, RootBuilder, Spec, SpecBuilder, User,
};
use serde::{Deserialize, Serialize};

use super::manifest::{self, ManifestDoc};
use super::util::{effective_command, open_stores, resolve_or_pull};

/// `spec` of `kind: Image` — either `pull: <ref>` or `build: {...}` (mutually
/// exclusive; clear error if both are missing).
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct ImageSpec {
    pull: Option<String>,
    build: Option<BuildSpec>,
    /// `kind: Secret` holding `username`/`password` for the registry this image
    /// is pulled from.
    ///
    /// Without it the pull uses the machine's credential vault
    /// (`delonix image login`) — per-MACHINE state that a manifest cannot
    /// carry. A `kind: Image` naming a private registry therefore applied
    /// cleanly on the host where someone had logged in and failed on every
    /// other one, with an authentication error about a registry the manifest
    /// never mentioned a credential for. Naming a Secret makes the document
    /// self-contained, which is the whole point of GitOps.
    ///
    /// Only meaningful with `pull:` — a `build:` produces an image locally and
    /// authenticates nowhere.
    #[serde(
        default,
        rename = "pullSecret",
        skip_serializing_if = "Option::is_none"
    )]
    pull_secret: Option<String>,
}

/// Dry-run: the spec with every `#[serde(default)]` materialized.
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: ImageSpec = manifest::spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

/// Field names accepted in the `spec` of `kind: Image`, for the unknown-field warning.
pub(crate) const IMAGE_SPEC_FIELDS: &[&str] = &["pull", "build", "pullSecret"];

/// Fields the reconciler compares for a `kind: Image`.
///
/// `ref` converges HOT — «converging» an image means fetching the ref, and
/// nothing is destroyed doing it. That is the opposite of every other Kind's
/// cold field, and it follows from what an image IS: shared, content-addressed
/// cache, not a resource with a lifecycle.
pub(crate) const RECONCILED_IMAGE_FIELDS: &[&str] = &["ref", "digest", "inputs"];

/// The reference a `kind: Image` document is ABOUT.
///
/// **An image's identity is its ref, never `metadata.name`.** `presence()` used
/// to resolve the document name, so a `kind: Image` named `web-base` with
/// `pull: nginx:alpine` reported as absent even with `nginx:alpine` sitting in
/// the store — measured on this host: `image ls` listed it, the plan said
/// `+ Image/web-base`. Every `stack ls`/`describe`/`plan` was wrong for any
/// document whose name was not literally the tag.
pub(crate) fn image_ref(doc: &ManifestDoc) -> Option<String> {
    let spec: ImageSpec = manifest::spec_of(doc).ok()?;
    spec.pull.or_else(|| spec.build.map(|b| b.tag))
}

/// What the manifest declares, for the reconciler.
pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: ImageSpec = manifest::spec_of(doc)?;
    let mut f = std::collections::BTreeMap::new();
    // A BUILT image does not converge, and saying so is the honest answer.
    // There is no build cache: `apply` reruns the build and replaces the tag
    // every single time. Reporting `=` would be a lie, and reporting a change on
    // every plan would make `--detailed-exitcode` return 2 forever in any repo
    // that builds an image — breaking the drift gate for everyone else.
    let built = spec.build.is_some();
    // A buildpack build DOES converge: it keeps the App's record of what it
    // was built from, so the plan compares the source tree, not a rebuild.
    let mut buildpack = false;
    if let Some(b) = &spec.build {
        check_buildpack(&doc.metadata.name, b)?;
        if let Some(bp) = &b.buildpack {
            buildpack = true;
            f.insert(
                "inputs".into(),
                super::app::buildpack_inputs(&doc.metadata.name, &b.context, bp, &b.tag)?,
            );
        }
    }
    if let Some(r) = image_ref(doc) {
        f.insert("ref".into(), r.clone());
        // A ref pinned by digest is the only case where the DESIRED digest is
        // knowable without asking a registry — and asking one would make
        // computing a plan a network round-trip. For a moving tag the plan
        // compares the ref alone; that a tag may have moved upstream is not
        // something a local plan can see, and pretending otherwise would be
        // worse than the gap.
        if let Some((_, digest)) = r.split_once("@sha256:") {
            f.insert("digest".into(), format!("sha256:{digest}"));
        }
    }
    Ok(super::reconcile::Desired {
        kind: k::IMAGE.into(),
        name: doc.metadata.name.clone(),
        fields: f,
        converges: !built || buildpack,
        // Shared content: the same `nginx:alpine` backs every stack on the host.
        ownable: false,
    })
}

/// What is on the machine, for the reconciler — keyed by the DOCUMENT name (that
/// is what the plan matches on) but resolved by the REF.
pub(crate) fn actual(docs: &[ManifestDoc]) -> Result<Vec<super::reconcile::Actual>> {
    let (images, _) = open_stores()?;
    let mut out = Vec::new();
    for doc in manifest::of_kind(docs, k::IMAGE) {
        let Some(r) = image_ref(doc) else { continue };
        let Ok(img) = images.resolve(&r) else {
            continue;
        };
        let mut f = std::collections::BTreeMap::new();
        f.insert("ref".into(), r);
        f.insert("digest".into(), img.id.clone());
        let buildpack = manifest::spec_of::<ImageSpec>(doc)
            .ok()
            .and_then(|s| s.build)
            .is_some_and(|b| b.buildpack.is_some());
        if buildpack {
            f.insert(
                "inputs".into(),
                super::app::recorded_inputs(&doc.metadata.name, &img.id),
            );
        }
        out.push(super::reconcile::Actual {
            kind: k::IMAGE.into(),
            name: doc.metadata.name.clone(),
            fields: f,
            owner: None,
            last_applied: None,
            protect: false,
        });
    }
    Ok(out)
}

/// Converges an image: fetch the ref. Nothing is destroyed — an image is cache.
pub(crate) fn converge(name: &str, diffs: &[super::reconcile::FieldDiff]) -> Result<()> {
    let (images, _) = open_stores()?;
    for d in diffs {
        match d.field.as_str() {
            "ref" | "digest" => {
                if let Some(r) = &d.to {
                    resolve_or_pull(&images, r)?;
                }
            }
            other => {
                return Err(Error::Invalid(format!(
                    "image/{name}: '{other}' does not converge hot — bug in \
                     `reconcile::hot_fields`"
                )))
            }
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct BuildSpec {
    #[serde(default = "default_context")]
    context: PathBuf,
    file: Option<PathBuf>,
    tag: String,
    /// `ARG` overrides (`KEY=VALUE`) — same semantics as the CLI's `--build-arg`:
    /// only takes effect for a name the Dockerfile actually declares.
    #[serde(default, rename = "buildArgs")]
    build_args: Vec<String>,
    /// Bypasses the layer cache — same as the CLI's `--no-cache`.
    #[serde(default, rename = "noCache")]
    no_cache: bool,
    /// `id=<name>,src=<path>` entries — same as the CLI's repeatable `--secret`.
    #[serde(default)]
    secrets: Vec<String>,
    /// `linux/<arch>` — same as the CLI's `--platform`.
    #[serde(default)]
    platform: Option<String>,
    /// Name or index of a multi-stage `FROM ... AS <name>` stage to stop the
    /// build at — same as the CLI's `--target`.
    #[serde(default)]
    target: Option<String>,
    /// Build from the source with Cloud Native Buildpacks instead of a
    /// Dockerfile (ADR-0123 D1, what a `kind: App` did): `context` is the
    /// source and `tag` the image. `file`, `target`, `buildArgs`, `secrets`,
    /// `platform` and `noCache` belong to a Dockerfile and are refused beside it.
    #[serde(default)]
    buildpack: Option<super::app::Buildpack>,
}

/// Refuses a Dockerfile field written beside `build.buildpack`: the CNB build
/// reads none of them, and one silently ignored reads as applied.
fn check_buildpack(name: &str, b: &BuildSpec) -> Result<()> {
    if b.buildpack.is_none() {
        return Ok(());
    }
    let written: Vec<&str> = [
        ("file", b.file.is_some()),
        ("target", b.target.is_some()),
        ("buildArgs", !b.build_args.is_empty()),
        ("secrets", !b.secrets.is_empty()),
        ("platform", b.platform.is_some()),
        ("noCache", b.no_cache),
    ]
    .into_iter()
    .filter_map(|(f, on)| on.then_some(f))
    .collect();
    if written.is_empty() {
        return Ok(());
    }
    Err(Error::Invalid(super::po::tf(
        "Image '{name}': `build.buildpack` builds from the source with Cloud Native Buildpacks, and {fields} belong to a Dockerfile build — remove them, or the buildpack",
        &[("name", name), ("fields", &written.join(", "))],
    )))
}

/// Accepted keys of the `spec.build` block, for the nested unknown-field
/// warning. Must carry every accepted spelling — `BuildSpec` has no
/// `deny_unknown_fields`, so without this a typo inside `build:` (`platfrom:`,
/// `contex:`) is swallowed: the top-level `IMAGE_SPEC_FIELDS` guard only sees
/// the spec's own keys (`pull`/`build`/`pullSecret`) and accepts `build` as a
/// whole, the same gap `Volume`/`ObjectStorage` close with their own nested
/// guards. The ordering mirrors `BuildSpec`'s declaration.
pub(crate) const BUILD_FIELDS: &[&str] = &[
    "context",
    "file",
    "tag",
    "buildArgs",
    "noCache",
    "secrets",
    "platform",
    "target",
    "buildpack",
];

/// Warns about unknown keys INSIDE the `build:` block — the top-level guard only
/// sees the spec's own keys. Called from the manifest load.
pub(crate) fn warn_unknown_nested(doc: &ManifestDoc) {
    manifest::warn_unknown_fields_in(doc, "build", BUILD_FIELDS);
}

fn default_context() -> PathBuf {
    PathBuf::from(".")
}

// A CLI enum parsed once per invocation, not a hot path — the same
// justification `VmSub` already carries. `Vm { action: VmSub }` became the
// outlier once the VM-only variants (build/convert/import/init) moved OUT of
// this enum and into `VmSub` alone.
#[derive(clap::Args)]
pub struct PullArgs {
    image: String,
    /// Verify the cosign signature with this public key (PEM) AFTER the
    /// pull, and fail if it does not match. Without this, a pull is not
    /// authenticated beyond the registry's own digest.
    #[arg(value_hint = clap::ValueHint::FilePath, long, value_name = "PEM")]
    verify: Option<PathBuf>,
    /// Print only the image id, without the progress.
    #[arg(short = 'q', long)]
    quiet: bool,
}

// The flags of the image verbs this engine ALSO exposes at the root as
// Docker/Podman aliases (`delonix images`/`push`/`rmi`/`tag`/`save`/`load`).
// Same discipline as #930's container structs and `PullArgs` above: ONE flag
// definition shared by the root alias and the `image <verb>` form, so the two
// cannot drift into accepting different flags.
#[derive(clap::Args)]
pub struct LsArgs {
    /// Accepted for Docker/Podman parity (`docker images -a`): Delonix already
    /// lists every image, the untagged `<none>` ones included, so there is no
    /// hidden intermediate-image set for this to reveal — it has no effect.
    #[arg(short = 'a', long)]
    pub(crate) all: bool,
    /// Print only the image IDs, one per image and deduplicated across tags —
    /// `docker images -q`. Composes with `rm`/`rmi`. Ignored with `-o json`.
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,
    /// Output format: `table` (default) or `json` (ADR-0005).
    // `pub(crate)` because `verbs.rs` (the generic `get images`) builds this
    // struct by hand to reach the SAME handler as `image ls` / `images`.
    #[arg(short = 'o', long = "output", value_enum, default_value_t)]
    pub(crate) output: super::output::OutputFormat,
}

#[derive(clap::Args)]
pub struct TagArgs {
    #[arg(add = ArgValueCandidates::new(super::complete::images))]
    source: String,
    target: String,
}

#[derive(clap::Args)]
pub struct RemoveArgs {
    // `pub(crate)` because `verbs.rs` (the generic `delete image`) builds this
    // struct by hand to reach the SAME handler as `image rm` / `rmi`.
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::images))]
    pub(crate) images: Vec<String>,
    /// Remove it even if a container still uses it.
    #[arg(short = 'f', long)]
    pub(crate) force: bool,
}

#[derive(clap::Args)]
pub struct SaveArgs {
    #[arg(required = true, add = ArgValueCandidates::new(super::complete::images))]
    images: Vec<String>,
    /// Destination file. Without it the archive goes to stdout, for a pipe or a redirect.
    #[arg(value_hint = clap::ValueHint::FilePath, short = 'o', long = "output", value_name = "FILE")]
    output: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct LoadArgs {
    /// Archive to read (`.tar`; a `.tar.gz` must be gunzipped first). Without it, stdin.
    #[arg(value_hint = clap::ValueHint::FilePath, short = 'i', long = "input", value_name = "FILE")]
    input: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct PushArgs {
    #[arg(add = ArgValueCandidates::new(super::complete::images))]
    name: String,
    target: Option<String>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum ImageCmd {
    /// Pull an image from a registry.
    Pull(PullArgs),
    /// List local images.
    // `list` so `delonix image list` matches Docker/Podman muscle-memory; `ls`
    // stays the canonical name the stability doc promises.
    #[command(visible_alias = "list")]
    Ls(LsArgs),
    /// Full detail of one or more images as a JSON array (`docker image inspect`).
    Inspect {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::images))]
        names: Vec<String>,
    },
    /// Exit 0 if the image exists locally, 1 if not — prints nothing (`podman image exists`).
    Exists {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        name: String,
    },
    /// Remove one name/tag from an image without deleting its content (`podman untag`).
    Untag {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        name: String,
    },
    /// Human-readable detail of one or more images, `kubectl describe`-style.
    ///
    /// Tags/digest/size/layers + the OCI config: entrypoint/cmd/env/workdir.
    Describe {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::images))]
        names: Vec<String>,
    },
    /// Give another name/tag to a local image (copies nothing — it's just a new
    /// name for the same content).
    Tag(TagArgs),
    /// Layers of an image (digest + size), from base to top.
    History {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
    },
    /// Show how two images differ at the layer level.
    ///
    /// Lists the layer blobs only in the first image, only in the second, and
    /// the ones they share, read straight from the stored records (the same
    /// layer set `image history` prints). Read-only — nothing is pulled.
    /// Podman has `podman image diff`; Docker does not.
    Diff {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image_a: String,
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image_b: String,
    },
    /// Layer stack of one image, base to top, as an indented tree.
    ///
    /// Like `podman image tree`, trimmed to what the record holds: an indented
    /// list of the image's layers with each blob's size, base at the top and
    /// the newest layer at the bottom. Same data source as `image history`,
    /// read-only.
    Tree {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
    },
    /// Verify the cosign signature of a local image against a public key.
    Verify {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
        /// Public key in PEM.
        #[arg(value_hint = clap::ValueHint::FilePath, value_name = "PEM")]
        key: PathBuf,
    },
    /// Sign an image with cosign-compatible ECDSA-P256, publishing the
    /// signature next to it in the registry.
    ///
    /// The private key is generated on first use, at
    /// `<DELONIX_ROOT>/keys/image-signing.key` (or `--key`) — never printed.
    /// Prints the path of the PUBLIC key instead, for distributing to
    /// whoever will run `image verify`.
    Sign {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
        /// Private signing key (PEM). Generated there on first use if omitted.
        #[arg(long, value_hint = clap::ValueHint::FilePath, value_name = "PEM")]
        key: Option<PathBuf>,
        /// Sign again even if this image already has a signature.
        #[arg(long)]
        force: bool,
    },
    /// SBOM + CVE scan of an image.
    ///
    /// Reads the layers from the CAS, without running anything. Pulls the
    /// image if missing. See `--sbom`, `--fail-on`, `--update`.
    Scan {
        /// Image to scan (optional with `--update`).
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: Option<String>,
        /// List the SBOM (installed packages) instead of scanning.
        #[arg(long)]
        sbom: bool,
        /// Fail (exit 1) if there are vulnerabilities >= this severity
        /// (low|medium|high|critical) — gate for CI.
        #[arg(long = "fail-on", value_name = "SEV")]
        fail_on: Option<String>,
        /// Gate on a declarative policy file (JSON: `fail_on`, `ignore` waiver
        /// list, `ignore_unfixed`). Richer CI gate than `--fail-on`; takes
        /// precedence over it. Exits 1 on failure.
        #[arg(long = "policy", value_name = "FILE")]
        policy: Option<String>,
        /// Report the vulnerability delta against another image (added/removed
        /// CVEs), like `docker scout compare`, instead of the dashboard.
        #[arg(long = "compare-to", value_name = "IMAGE")]
        compare_to: Option<String>,
        /// Sync the CVE feed to the local database (used afterwards by each scan).
        #[arg(long)]
        update: bool,
        /// Feed source for `--update`: URL or file (or $DELONIX_ADVISORY_FEED).
        /// Without either, the live OSV Debian and Alpine exports.
        #[arg(long = "feed", value_name = "URL|FILE")]
        feed: Option<String>,
        /// List every vulnerability, not only the riskiest ten.
        #[arg(long)]
        all: bool,
        /// Explain one vulnerability: whether it is exploited, who reported
        /// and published it, its impact if not fixed, and its fix.
        #[arg(long = "cve", value_name = "ID")]
        cve: Option<String>,
        /// Output format of the scan report: `table` (default) or `json` —
        /// one document with every finding, for CI and for comparing with
        /// other scanners (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
    },
    /// The image's SBOM as an SPDX 2.3 document, not the table `scan
    /// --sbom` prints.
    ///
    /// `delonix build` writes this automatically for every image it commits
    /// that has a package database this scanner reads (`apk`/`dpkg`) — this
    /// just prints the cached file (instant). For a pulled or older image
    /// that never went through this engine's `build`, it computes and
    /// caches one on the spot.
    Sbom {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
        /// Attach the SBOM to the image in its registry as an in-toto
        /// attestation (OCI 1.1 referrer, cosign/buildx-compatible), instead of
        /// only printing it. Requires a registry reference the image was pushed to.
        #[arg(long)]
        attach: bool,
    },
    /// List the attestations attached to an image in its registry.
    ///
    /// The read side of `image sbom --attach`, via the OCI 1.1 Referrers API.
    /// One line per referrer: digest, artifactType, predicate type.
    Attestations {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
    },
    /// Print or attach the SLSA provenance a `build --provenance` cached.
    ///
    /// `--attach` publishes it to the image's registry as an in-toto
    /// attestation (OCI 1.1 referrer), like `sbom --attach`.
    Provenance {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
        /// Attach the provenance to the image in its registry as an in-toto
        /// attestation, instead of only printing it.
        #[arg(long)]
        attach: bool,
    },
    /// Remove a local image.
    // `rm` so `delonix image rm` matches `docker image rm` exactly (the root
    // alias is `delonix rmi`); `remove` stays the canonical the stability doc
    // promises.
    #[command(visible_alias = "rm")]
    Remove(RemoveArgs),
    /// Remove unused images and the CAS blobs nobody references any more.
    ///
    /// By default only the DANGLING ones (no tag); `--all` also drops tagged
    /// images that no container uses. Containers and volumes are untouched —
    /// see `container prune` and `volume prune`.
    Prune {
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short = 'f', long)]
        force: bool,
        /// Also remove unused images that DO have a tag (not just the dangling ones).
        #[arg(short, long)]
        all: bool,
        /// Say what would be removed, and remove nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Export an OCI runtime bundle (rootfs + config.json) for `runc`/`crun`.
    Export {
        #[arg(add = ArgValueCandidates::new(super::complete::images))]
        image: String,
        #[arg(value_hint = clap::ValueHint::DirPath)]
        dir: PathBuf,
        /// Emit a ROOTLESS bundle: add a user namespace and the current user's
        /// uid/gid mappings (container root -> your uid, then the delegated
        /// subuids), so `runc`/`crun` run it without root. Without it the bundle
        /// has no mappings and only runs as real root (`runc` refuses it rootless
        /// with "requires user namespaces"). The mappings are specific to THIS
        /// user, so the bundle is tied to this host's `/etc/subuid`.
        #[arg(long)]
        rootless: bool,
    },
    /// Save an image to a portable archive (`docker save`'s counterpart).
    ///
    /// The way to move an image to another machine with no registry. The
    /// archive is an OCI layout WITH the legacy `manifest.json`, so `delonix
    /// image load`, `docker load`, `podman load` and `ctr images import` all
    /// read it.
    Save(SaveArgs),
    /// Load an image from an archive (the counterpart of `save`).
    ///
    /// Reads archives produced by `delonix image save`, `docker save` or
    /// `podman save`.
    Load(LoadArgs),
    /// Create an image from a rootfs tarball (`docker import`).
    ///
    /// The counterpart of `export`: a filesystem tar (plain or gzip) becomes a
    /// single-layer image. Unlike `load`, the tar carries no image metadata, so
    /// the new image has an empty config (no CMD/ENV) — set those at `run` time.
    Import {
        /// The rootfs tar (plain or gzip). `-` reads from stdin.
        input: String,
        /// Name/tag for the new image (e.g. `app:imported`). Optional, like Docker.
        reference: Option<String>,
    },
    /// Search Docker Hub for images (`docker search`).
    ///
    /// Queries the public Docker Hub catalog (docker.io) and prints the
    /// matches: name, stars, official, and a short description.
    Search {
        /// The term to search for (e.g. `nginx`).
        term: String,
        /// Cap the number of results (`docker search --limit`). Default 25.
        #[arg(long, default_value_t = 25, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=100))]
        limit: usize,
    },
    /// Apply the `kind: Image` documents of a manifest.
    ///
    /// `pull` is idempotent by reference; `build` rebuilds and replaces the
    /// tag on each apply.
    Apply {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
    /// Build an image from a Dockerfile or Delonixfile.
    // A pure alias of the root `delonix build`: same `BuildArgs`, same handler,
    // same build engine. It only adds the Docker/Podman muscle-memory of typing
    // the verb under the `image` group.
    Build(super::build::BuildArgs),
    /// Authenticate to an OCI registry.
    ///
    /// Stores the credentials in `<root>/auth.json`, docker/podman format.
    /// The password ALWAYS comes from stdin — never from an argument (it
    /// would end up in the shell history and in /proc).
    Login {
        /// Registry (e.g. `ghcr.io`, `docker.io`).
        registry: String,
        #[arg(short = 'u', long = "username")]
        username: String,
        /// Read the password/token from stdin (the only supported way).
        #[arg(long = "password-stdin")]
        password_stdin: bool,
    },
    /// Remove the stored credentials of a registry.
    Logout {
        #[arg(add = ArgValueCandidates::new(super::complete::registries))]
        registry: String,
    },
    /// Publish a local image to an OCI registry.
    ///
    /// Without `target`, publishes under the image's own reference.
    Push(PushArgs),
}

pub fn run(action: ImageCmd) -> Result<()> {
    // login/logout are agnostic to container-vs-VM (same auth.json).
    match &action {
        ImageCmd::Login {
            registry,
            username,
            password_stdin,
        } => {
            return cmd_login(registry, username, *password_stdin);
        }
        ImageCmd::Logout { registry } => {
            let root = super::util::state_root();
            // A logout that removed nothing used to print the removal line and
            // exit 0, so a mistyped registry read as a success while the real
            // credentials stayed on disk. `auth::logout` already answers whether
            // they existed; the answer is what the caller is told.
            if !delonix_oci::auth::logout(&root, registry)? {
                let stored = delonix_oci::auth::hosts(&root);
                let known = if stored.is_empty() {
                    super::po::t("no registry has stored credentials").to_string()
                } else {
                    super::po::tf("stored for: {list}", &[("list", &stored.join(", "))])
                };
                return Err(Error::Invalid(super::po::tf(
                    "no credentials stored for {registry} — nothing was removed ({known})",
                    &[("registry", registry), ("known", &known)],
                )));
            }
            println!(
                "{}",
                super::po::tf(
                    "credentials for {registry} removed",
                    &[("registry", registry)]
                )
            );
            return Ok(());
        }
        _ => {}
    }
    let (images, store) = open_stores()?;
    match action {
        ImageCmd::Pull(PullArgs {
            image,
            verify,
            quiet,
        }) => cmd_pull(&images, &image, verify.as_deref(), quiet),
        // `all` is accepted for Docker parity only (see `LsArgs`): the listing
        // already includes every image, so there is nothing extra to surface.
        ImageCmd::Ls(LsArgs {
            all: _,
            quiet,
            output,
        }) => cmd_ls(&images, quiet, output),
        ImageCmd::Inspect { names } => cmd_inspect(&images, &names),
        ImageCmd::Exists { name } => cmd_exists(&images, &name),
        ImageCmd::Untag { name } => cmd_untag(&images, &name),
        ImageCmd::Describe { names } => cmd_describe(&images, &names),
        ImageCmd::Tag(TagArgs { source, target }) => cmd_tag(&images, &source, &target),
        ImageCmd::History { image } => cmd_history(&images, &image),
        ImageCmd::Diff { image_a, image_b } => cmd_diff(&images, &image_a, &image_b),
        ImageCmd::Tree { image } => cmd_tree(&images, &image),
        ImageCmd::Verify { image, key } => cmd_verify(&images, &image, &key),
        ImageCmd::Sign { image, key, force } => cmd_sign(&images, &image, key.as_deref(), force),
        ImageCmd::Scan {
            image,
            sbom,
            fail_on,
            policy,
            compare_to,
            update,
            feed,
            all,
            cve,
            output,
        } => {
            if update {
                super::scan::cmd_scan_update(feed)
            } else {
                let image = image.ok_or_else(|| {
                    Error::Invalid(
                        super::po::t(
                            "specify the image to scan, or use `--update` to sync the feed",
                        )
                        .into(),
                    )
                })?;
                super::scan::cmd_scan(
                    &image,
                    super::scan::ScanOpts {
                        sbom,
                        fail_on: fail_on.as_deref(),
                        policy: policy.as_deref(),
                        compare_to: compare_to.as_deref(),
                        all,
                        cve: cve.as_deref(),
                        output,
                    },
                )
            }
        }
        ImageCmd::Sbom { image, attach } => super::scan::cmd_sbom(&image, attach),
        ImageCmd::Attestations { image } => super::scan::cmd_attestations(&image),
        ImageCmd::Provenance { image, attach } => super::scan::cmd_provenance(&image, attach),
        ImageCmd::Remove(RemoveArgs {
            images: refs,
            force,
        }) => super::container::for_each_id(&refs, |r| cmd_rm(&images, &store, r, force)),
        ImageCmd::Prune {
            force,
            all,
            dry_run,
        } => cmd_prune(&images, &store, force, all, dry_run),
        ImageCmd::Export {
            image,
            dir,
            rootless,
        } => cmd_export(&images, &image, &dir, rootless),
        ImageCmd::Save(SaveArgs {
            images: refs,
            output,
        }) => cmd_save(&images, &refs, output.as_deref()),
        ImageCmd::Load(LoadArgs { input }) => cmd_load(&images, input.as_deref()),
        ImageCmd::Import { input, reference } => cmd_import(&images, &input, reference.as_deref()),
        ImageCmd::Search { term, limit } => cmd_search(&term, limit),
        ImageCmd::Apply { file } => {
            let path = manifest::resolve_path(file)?;
            let docs = manifest::load(&path)?;
            apply(&docs)
        }
        // A pure alias of the root `delonix build`: forward to the one build
        // handler so there is a single build engine. The stores opened above go
        // unused on this arm — `build::run` opens its own, like the root verb.
        ImageCmd::Build(args) => super::build::run(args),
        ImageCmd::Push(PushArgs { name, target }) => cmd_push(&images, &name, target.as_deref()),
        ImageCmd::Login { .. } | ImageCmd::Logout { .. } => {
            unreachable!("tratados acima")
        }
    }
}

/// `image login` — reads the password from stdin (mandatory: an argument would end up
/// in the shell history and be visible in /proc) and delegates to `delonix_oci::auth`.
fn cmd_login(registry: &str, username: &str, password_stdin: bool) -> Result<()> {
    if !password_stdin {
        return Err(Error::Invalid(
            super::po::t(
                "use --password-stdin (e.g.: `gh auth token | delonix image login ghcr.io -u USER --password-stdin`)",
            )
            .into(),
        ));
    }
    let mut pw = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut pw).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::t("reading the password from stdin")
        ))
    })?;
    let pw = pw.trim();
    if pw.is_empty() {
        return Err(Error::Invalid(
            super::po::t("empty password on stdin").into(),
        ));
    }
    // Saved first and checked by nobody, a wrong password answered «saved» and
    // showed up as a failed pull, days later (#1803).
    if !delonix_oci::registry::credentials_accepted(registry, username, pw)? {
        return Err(Error::Registry(super::po::tf(
            "{registry} refused these credentials; nothing was saved",
            &[("registry", registry)],
        )));
    }
    delonix_oci::auth::login(&super::util::state_root(), registry, username, pw)?;
    println!(
        "{}",
        super::po::tf(
            "login to {registry} saved (auth.json)",
            &[("registry", registry)],
        )
    );
    Ok(())
}

/// `(username, password)` out of a `kind: Secret`, for a registry pull.
///
/// The key names are the ones a registry credential is universally called, and
/// a secret that has neither is refused NAMING what it has instead: the common
/// mistake is a secret built for something else (a `token`, a `password` with
/// no user) being pointed at a registry, and "unauthorized" from the far end
/// would send the reader looking at the registry rather than at the secret.
fn registry_creds_from_secret(image: &str, secret: &str) -> Result<(String, String)> {
    let store = delonix_state::SecretStore::open(super::util::state_root())?;
    let s = store.load(secret)?;
    let user = s
        .data
        .get("username")
        .or_else(|| s.data.get("user"))
        .cloned();
    let pass = s
        .data
        .get("password")
        .or_else(|| s.data.get("token"))
        .cloned();
    match (user, pass) {
        (Some(u), Some(p)) => Ok((u, p)),
        _ => {
            let mut have: Vec<&str> = s.data.keys().map(String::as_str).collect();
            have.sort_unstable();
            Err(Error::Invalid(super::po::tf(
                "Image '{image}': secret '{secret}' needs `username` and `password` (it has: {have})",
                &[("image", image), ("secret", secret), ("have", &have.join(", "))],
            )))
        }
    }
}

pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    let (images, store) = open_stores()?;
    for doc in manifest::of_kind(docs, k::IMAGE) {
        let name = &doc.metadata.name;
        let spec: ImageSpec = manifest::spec_of(doc)?;
        // WHERE the field applies is checked BEFORE the secret is resolved. The
        // other order produced the wrong error: a `pullSecret` on a `build:`
        // reported that the secret lacked `username`/`password`, sending the
        // reader to fix a secret when the problem is a field in the wrong
        // place. Refusing beats ignoring — the author believes the build is
        // authenticating somewhere, and it is not.
        if spec.pull_secret.is_some() && spec.pull.is_none() {
            return Err(Error::Invalid(super::po::tf(
                "Image '{name}': pullSecret only applies to `pull:` — a `build:` produces the image locally and authenticates nowhere",
                &[("name", name)],
            )));
        }
        let creds = match &spec.pull_secret {
            Some(sref) => Some(registry_creds_from_secret(name, sref)?),
            None => None,
        };
        match (spec.pull, spec.build) {
            (Some(reference), None) => {
                super::util::resolve_or_pull_with_creds(&images, &reference, creds)?;
                println!(
                    "{}",
                    super::po::tf(
                        "image/{name}: ensured ({reference})",
                        &[("name", name), ("reference", &reference)],
                    )
                );
            }
            (None, Some(b)) if b.buildpack.is_some() => {
                check_buildpack(name, &b)?;
                let bp = b.buildpack.as_ref().expect("guarded");
                super::app::build_image(&images, &store, name, &b.context, bp, &b.tag)?;
            }
            (None, Some(b)) => {
                let file = b
                    .file
                    .unwrap_or_else(|| super::build::default_build_file(&b.context));
                let build_args = super::build::parse_build_args(&b.build_args);
                let secrets = super::build::parse_build_secrets(&b.secrets)?;
                let platform = b
                    .platform
                    .as_deref()
                    .map(super::build::parse_platform)
                    .transpose()?;
                let img = super::build::build_from_spec(
                    &b.context,
                    &file,
                    &b.tag,
                    &build_args,
                    !b.no_cache,
                    &secrets,
                    platform.as_deref(),
                    b.target.as_deref(),
                    super::build::BuildNet::Default,
                )?;
                println!(
                    "image/{name}: {} ({})",
                    super::po::t("built"),
                    img.short_id()
                );
            }
            (Some(_), Some(_)) => {
                return Err(Error::Invalid(super::po::tf(
                    "image/{name}: spec has BOTH `pull` AND `build` — only one of the two",
                    &[("name", name)],
                )))
            }
            (None, None) => {
                return Err(Error::Invalid(super::po::tf(
                    "image/{name}: spec has neither `pull` nor `build`",
                    &[("name", name)],
                )))
            }
        }
    }
    Ok(())
}

pub(crate) fn cmd_pull(
    images: &ImageStore,
    reference: &str,
    verify: Option<&std::path::Path>,
    quiet: bool,
) -> Result<()> {
    // Per-layer progress block (`docker pull`-style): one line per layer,
    // digest + bar + bytes, «already exists» for layers the CAS already
    // holds. The old single aggregate bar («layer N/M») could only ever show
    // one of the layers downloading in PARALLEL; the shared renderer
    // (`output::PullRenderer`, also behind `container run`'s pull-on-miss)
    // shows them all. History of the aggregate line — a pull that looked
    // hung for hundreds of MB — in `pull_from_registry_with_creds_full`'s
    // doc comment.
    super::util::QUIET_PULL.store(quiet, std::sync::atomic::Ordering::Relaxed);
    let pulled = super::util::pull_pinned_with_layer_progress(images, reference, None, None)?;
    let img = pulled.image;
    // Verify AFTER the pull (the cosign signature lives in a tag alongside the
    // image in the registry, so we need it here). If it fails, the command fails —
    // the image stays local, but whoever asked for `--verify` knows it is untrusted.
    //
    // The check is pinned to the manifest the pull READ. Verifying `reference`
    // again fetched the tag a second time: a tag moved in between (or a
    // registry answering the two fetches differently) handed over an unsigned
    // image and printed «valid signature» for another one.
    if let Some(key) = verify {
        let pem = super::util::read_verify_key("--verify", key)?;
        let digest = delonix_oci::verify_pulled_signature_at(
            images.root(),
            &pulled.reference,
            &pulled.manifest_digest,
            &pem,
        )?;
        println!(
            "{}",
            super::po::tf(
                "valid signature for {reference} ({digest})",
                &[("reference", &pulled.reference), ("digest", &digest)],
            )
        );
    }
    // Signature trust (GAP-0017) and the CVE scan-on-pull already ran inside
    // the pull (`util::pull_once` → `scan::admit_pulled`), the one place every
    // fetch passes — not just this command.
    println!("{}", img.short_id());
    Ok(())
}

/// `image tag` — another name for the same content (does not copy layers).
fn cmd_tag(images: &ImageStore, source: &str, target: &str) -> Result<()> {
    images.tag(source, target)?;
    println!("{source} -> {target}");
    Ok(())
}

/// `image history` — the image's layers, from base to top.
///
/// The `#` is the position in the stack (0 = base), as in `docker history`. The size is
/// that of the COMPRESSED blob in the CAS — see the note in `image_size`.
fn cmd_history(images: &ImageStore, image: &str) -> Result<()> {
    let img = images.resolve(image)?;
    let steps = images.built(&img).steps;
    let mut by = steps.iter().filter(|(_, layer)| *layer).map(|(by, _)| by);
    let mut t = super::output::Table::new(&["#", "LAYER", "SIZE", "CREATED BY"]).right_align(2);
    for (i, dg) in img.layers.iter().enumerate() {
        let by = by
            .next()
            .map(|b| b.split_whitespace().collect::<Vec<_>>().join(" "));
        let size = std::fs::metadata(images.cas().path(dg))
            .map(|m| m.len())
            .unwrap_or(0);
        t.row(vec![
            i.to_string(),
            super::output::truncate(dg, 23),
            super::output::fmt_size(size),
            by.filter(|b| !b.is_empty())
                .map_or("-".into(), |b| super::output::truncate(&b, 60)),
        ]);
    }
    t.print();
    Ok(())
}

/// Size of one layer blob in the CAS, `0` when it cannot be read — the same
/// best-effort rule `cmd_history`/`describe_one` already use, so a layer whose
/// blob is gone still appears instead of aborting the whole listing.
fn layer_blob_size(images: &ImageStore, digest: &str) -> u64 {
    std::fs::metadata(images.cas().path(digest))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// `image diff` — the layer sets of two images, split into only-in-A,
/// only-in-B and shared. Works off `Image::layers` (the blob digests, base to
/// top), the same data `image history` prints — it is the only ancestry the
/// record holds (the uncompressed `diff_ids` live in the raw config blob, not
/// in `ImageConfig`), and it is enough to answer "how do these two differ".
fn cmd_diff(images: &ImageStore, image_a: &str, image_b: &str) -> Result<()> {
    let a = images.resolve(image_a)?;
    let b = images.resolve(image_b)?;
    let set_b: std::collections::HashSet<&str> = b.layers.iter().map(String::as_str).collect();
    let set_a: std::collections::HashSet<&str> = a.layers.iter().map(String::as_str).collect();

    let only_a: Vec<&String> = a
        .layers
        .iter()
        .filter(|l| !set_b.contains(l.as_str()))
        .collect();
    let only_b: Vec<&String> = b
        .layers
        .iter()
        .filter(|l| !set_a.contains(l.as_str()))
        .collect();
    // Preserve A's base-to-top order for the shared set so the listing reads
    // like a stack, not a hash dump.
    let shared: Vec<&String> = a
        .layers
        .iter()
        .filter(|l| set_b.contains(l.as_str()))
        .collect();

    println!(
        "{}",
        super::po::tf(
            "Comparing {a} and {b} by layer",
            &[("a", image_a), ("b", image_b)],
        )
    );
    let print_section = |label: String, layers: &[&String]| {
        println!("{label}");
        if layers.is_empty() {
            println!("  <none>");
            return;
        }
        for l in layers {
            println!(
                "  {}  {}",
                l,
                super::output::fmt_size(layer_blob_size(images, l))
            );
        }
    };
    print_section(
        super::po::tf(
            "Only in {image} ({n}):",
            &[("image", image_a), ("n", &only_a.len().to_string())],
        ),
        &only_a,
    );
    print_section(
        super::po::tf(
            "Only in {image} ({n}):",
            &[("image", image_b), ("n", &only_b.len().to_string())],
        ),
        &only_b,
    );
    print_section(
        super::po::tf("Shared ({n}):", &[("n", &shared.len().to_string())]),
        &shared,
    );
    Ok(())
}

/// `image tree` — the layer stack of one image, base to top, indented. Reuses
/// `Image::layers` (what `image history` lists); deeper ancestry (a graph of
/// parent images) is not something the record keeps, so this stays a single
/// image's layer list, which is what `podman image tree` shows for an image
/// with no cached children.
fn cmd_tree(images: &ImageStore, image: &str) -> Result<()> {
    let img = images.resolve(image)?;
    let total = image_size(images, &img)
        .map(super::output::fmt_size)
        .unwrap_or_else(|| "<unknown>".into());
    println!(
        "{}",
        super::po::tf(
            "{name} ({id})  {size}",
            &[("name", image), ("id", &img.short_id()), ("size", &total),],
        )
    );
    if img.layers.is_empty() {
        println!("  {}", super::po::t("<no layers>"));
        return Ok(());
    }
    println!("{}", super::po::t("Layers (base -> top):"));
    let last = img.layers.len() - 1;
    for (i, dg) in img.layers.iter().enumerate() {
        // A box-drawing connector makes the stack read as a tree at a glance;
        // the last layer gets the corner, the rest the tee.
        let branch = if i == last { "└──" } else { "├──" };
        println!(
            "  {branch} {}  {}",
            super::output::truncate(dg, 23),
            super::output::fmt_size(layer_blob_size(images, dg)),
        );
    }
    Ok(())
}

/// `image verify` — cosign signature against a public key.
fn cmd_verify(images: &ImageStore, image: &str, key: &std::path::Path) -> Result<()> {
    let pem = super::util::read_verify_key("<PEM>", key)?;
    let digest = delonix_oci::verify_signature(images, image, &pem)?;
    println!(
        "{}",
        super::po::tf(
            "OK: valid signature for {image} ({digest})",
            &[("image", image), ("digest", &digest)],
        )
    );
    Ok(())
}

/// `image sign` — the counterpart of [`cmd_verify`]. The private key never
/// touches stdout; only the path of the public key is printed, since that is
/// the half a caller actually needs to hand to someone else.
fn cmd_sign(
    images: &ImageStore,
    image: &str,
    key: Option<&std::path::Path>,
    force: bool,
) -> Result<()> {
    let key_path = match key {
        Some(k) => k.to_path_buf(),
        None => delonix_oci::sign::default_signing_key_path(images.root()),
    };
    let (digest, pubkey_path) = delonix_oci::sign::sign_image(images, image, &key_path, force)
        .map_err(|e| super::scan::only_local(images, image, e.into()))?;
    println!(
        "{}",
        super::po::tf(
            "signed {image} ({digest})",
            &[("image", image), ("digest", &digest)],
        )
    );
    println!(
        "{}",
        super::po::tf(
            "public key: {path} — share this with anyone who needs to `image verify`",
            &[("path", &pubkey_path.display().to_string())],
        )
    );
    Ok(())
}

/// `image push` — publishes a container image to an OCI registry.
fn cmd_push(images: &ImageStore, image: &str, destination: Option<&str>) -> Result<()> {
    // Without a destination, publishes under its own reference (the common case: the image
    // was already built with the destination registry's tag).
    let dest = destination.unwrap_or(image);
    delonix_oci::image::check_reference(
        delonix_oci::image::split_platform_tag(dest).map_or(dest, |(name, _)| name),
    )?;
    // The same bar as the pull: without it, an upload of a large image looked
    // hung for as long as it took.
    let label = format!("[push] {dest}");
    let digest = delonix_oci::registry::push_to_registry_with_progress(
        images,
        image,
        dest,
        Some(push_progress_bar(label)),
    )?;
    super::output::progress_done();
    println!("{dest}  {digest}");
    Ok(())
}

/// A push progress callback drawing `label`'s bar, redrawn at most every
/// ~2 MiB so the terminal is not hammered. Layers go out in parallel, so it
/// is called from several threads. (`vm image push` no longer goes through
/// here: it draws the per-layer block, `output::PullRenderer`.)
fn push_progress_bar(label: String) -> delonix_oci::registry::PushProgress {
    let last = std::sync::atomic::AtomicU64::new(0);
    std::sync::Arc::new(move |done: u64, total: u64| {
        use std::sync::atomic::Ordering::Relaxed;
        let prev = last.load(Relaxed);
        if done >= total || done.saturating_sub(prev) >= 2 * 1024 * 1024 || done < prev {
            last.store(done, Relaxed);
            super::output::progress_bar(&label, done, Some(total));
        }
    })
}

/// Size of an image = sum of its layers' blobs in the CAS.
///
/// **Not the "SIZE" from `docker images`**, which is the UNCOMPRESSED rootfs; here it is
/// what the image actually occupies on disk (compressed layers, shared among
/// images that reuse them). It is the only measure obtainable without decompressing
/// everything, and it is the one that answers the question asked of an `ls` ("how much
/// space does this use?"). A layer missing from the CAS does not count — hence `Option`
/// only when NOTHING is readable, so as not to report "0 B" for an image whose blobs
/// have disappeared.
pub(crate) fn image_size(images: &ImageStore, img: &delonix_oci::Image) -> Option<u64> {
    if img.layers.is_empty() {
        return None;
    }
    let mut total = 0u64;
    let mut seen_any = false;
    for l in &img.layers {
        if let Ok(m) = std::fs::metadata(images.cas().path(l)) {
            total += m.len();
            seen_any = true;
        }
    }
    seen_any.then_some(total)
}

/// `image ls -o json` row (ADR-0005): all tags (not just the first), full id,
/// numeric `created_unix`/`size_bytes` (`size_bytes` null when unmeasurable).
#[derive(serde::Serialize)]
struct ImageLsRow {
    repo_tags: Vec<String>,
    id: String,
    created_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    /// `None` when the container store could not be read (unknown, not "in
    /// use") — same "no users" vs "could not tell" distinction as
    /// `volume.rs`'s `volume_user_names`.
    #[serde(skip_serializing_if = "Option::is_none")]
    orphan: Option<bool>,
}

/// Whether a container's persisted image reference (`Container.image` —
/// whatever the user typed: bare name, `name:tag`, id, or digest) points at
/// this image.
///
/// **Bare names are normalised before the tag comparison.** Without this, a
/// container created as `container run alpine ...` (no explicit tag) stores
/// `image: "alpine"`, which never matches a `repo_tags` entry like
/// `"alpine:latest"` — found live while validating the orphan flag below:
/// `image remove alpine:latest` happily untagged the image while `c1` still
/// depended on it, exactly the silent breakage `cmd_rm`'s own doc-comment
/// says this check exists to prevent.
fn container_references_image(c_image: &str, img: &delonix_oci::Image) -> bool {
    c_image == img.id
        || delonix_oci::cas::strip(c_image) == delonix_oci::cas::strip(&img.id)
        || img
            .repo_tags
            .contains(&delonix_oci::image::normalise_tag(c_image))
}

/// Whether zero containers reference this image — same match
/// `cmd_rm` already uses to decide if a removal is safe, reused here
/// instead of a fresh lookup.
fn image_is_orphan(store: &delonix_state::Store, img: &delonix_oci::Image) -> Option<bool> {
    let cs = store.list().ok()?;
    Some(!cs.iter().any(|c| container_references_image(&c.image, img)))
}

fn cmd_ls(images: &ImageStore, quiet: bool, format: super::output::OutputFormat) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    let mut imgs = images.list()?;
    // CREATED is when the image was built, not when it was pulled.
    for img in &mut imgs {
        img.created_unix = images.built(img).created_unix.unwrap_or(img.created_unix);
    }
    // Newest first, as in `docker images`.
    imgs.sort_by_key(|i| std::cmp::Reverse(i.created_unix));
    // `-q` prints one id per image (already deduplicated — `list()` returns one
    // record per image, tags live inside it). JSON wins over `--quiet`, the same
    // precedence `container ps` applies.
    if quiet && format != super::output::OutputFormat::Json {
        for img in &imgs {
            println!("{}", img.short_id());
        }
        return Ok(());
    }
    let cstore = delonix_state::Store::open(super::util::state_root().join("containers")).ok();
    if format == super::output::OutputFormat::Json {
        let rows: Vec<ImageLsRow> = imgs
            .iter()
            .map(|img| ImageLsRow {
                repo_tags: img.repo_tags.clone(),
                id: img.id.clone(),
                created_unix: img.created_unix,
                size_bytes: image_size(images, img),
                orphan: cstore.as_ref().and_then(|s| image_is_orphan(s, img)),
            })
            .collect();
        return super::output::print_json(&rows);
    }
    let mut t =
        super::output::Table::new(&["REPOSITORY:TAG", "IMAGE ID", "CREATED", "SIZE", "ORPHAN"])
            .right_align(3);
    for img in imgs {
        let size = image_size(images, &img)
            .map(super::output::fmt_size)
            .unwrap_or_else(|| "-".into());
        let orphan = match cstore.as_ref().and_then(|s| image_is_orphan(s, &img)) {
            Some(true) => "yes",
            Some(false) => "-",
            None => "?",
        };
        // One row per tag — a multi-tag image used to show only the first,
        // hiding the other names it can also be pulled/referenced by.
        let tags: Vec<String> = if img.repo_tags.is_empty() {
            vec!["<none>".into()]
        } else {
            img.repo_tags.clone()
        };
        for tag in tags {
            t.row(vec![
                // `display_ref` strips the redundant `@sha256:…` (the tag already identifies it);
                // `truncate` is the safety net for huge repo names.
                super::output::truncate(&super::output::display_ref(&tag), 44),
                img.short_id(),
                // It used to be the raw epoch (`CRIADA(unix)`) — unreadable in a table.
                super::output::fmt_age(img.created_unix),
                size.clone(),
                orphan.to_string(),
            ]);
        }
    }
    t.print();
    Ok(())
}

/// `image inspect` — the full record of one or more images as a docker-style
/// JSON array.
///
/// The machine-readable counterpart of `describe`: it serializes the exact same
/// data source `describe` reads (the `Image` records `resolve` returns — id,
/// tags, layers and the OCI config), so the two can never disagree on what an
/// image is. `resolve` (not `resolve_or_pull`): inspecting is not fetching.
fn cmd_inspect(images: &ImageStore, names: &[String]) -> Result<()> {
    let mut imgs = Vec::with_capacity(names.len());
    for name in names {
        imgs.push(images.resolve(name)?);
    }
    let docs: Vec<serde_json::Value> = imgs
        .iter()
        .map(|img| {
            let mut v = serde_json::json!(img);
            let d = images.declared(img);
            v["config"]["labels"] = serde_json::json!(d.labels);
            v["config"]["volumes"] = serde_json::json!(d.volumes);
            v["config"]["stop_signal"] = serde_json::json!(d.stop_signal);
            v["config"]["healthcheck_options"] = serde_json::json!(d.health_options);
            v
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&docs).map_err(|e| Error::Invalid(e.to_string()))?
    );
    Ok(())
}

/// `image exists` — Podman's probe: no output, exit 0 if the image resolves
/// locally and exit 1 if it does not.
///
/// It uses the same `ImageStore::resolve` lookup `rm`/`describe` use, so "exists"
/// means exactly what every other image command means by it. The non-zero case
/// exits straight with code 1 instead of returning an error: returning one would
/// print a message (`podman image exists` never does) and map to the richer
/// not-found code 4, whereas the contract here is a silent clean 0/1.
fn cmd_exists(images: &ImageStore, name: &str) -> Result<()> {
    match images.resolve(name) {
        Ok(_) => Ok(()),
        Err(_) => std::process::exit(1),
    }
}

/// `image untag` — the inverse of `tag`: drop ONE name from an image, keeping
/// its content (and every other name) in place.
///
/// Scoped on purpose to the name mapping, never the blobs — if the name removed
/// was the last one the image is left dangling (`<none>`), exactly like `podman
/// untag`, and `image prune` is what reclaims the content later. Errors if the
/// image has no such name, so a typo is reported rather than silently doing
/// nothing.
fn cmd_untag(images: &ImageStore, name: &str) -> Result<()> {
    let mut img = images.resolve(name)?;
    let want = delonix_oci::image::normalise_tag(name);
    if !img.repo_tags.contains(&want) {
        return Err(Error::NotFound(super::po::tf(
            "{name} is not a name of this image",
            &[("name", &want)],
        )));
    }
    img.repo_tags.retain(|t| *t != want);
    images.save(&img)?;
    println!("{}", super::po::tf("untagged: {name}", &[("name", &want)]));
    Ok(())
}

/// `image describe` — human-readable detail, `kubectl describe`-style.
fn cmd_describe(images: &ImageStore, names: &[String]) -> Result<()> {
    for (i, name) in names.iter().enumerate() {
        // `resolve` (not `resolve_or_pull`): describing is not fetching — a
        // `describe` of a nonexistent image should say so, not spend
        // minutes pulling from the registry by mistake.
        let img = images.resolve(name)?;
        if i > 0 {
            println!();
        }
        describe_one(images, &img);
    }
    Ok(())
}

fn describe_one(images: &ImageStore, img: &delonix_oci::Image) {
    let mut d = super::output::Describe::new();
    d.field("ID", &img.id);
    d.field("Short ID", img.short_id());
    d.list("Tags", &img.repo_tags);
    d.field("Created", super::output::fmt_local(img.created_unix));
    d.field("Age", super::output::fmt_age(img.created_unix));
    d.field(
        "Size",
        image_size(images, img)
            .map(super::output::fmt_size)
            .unwrap_or_else(|| "<unknown>".into()),
    );

    // Layers with each blob's size — it's what shows WHERE the weight is.
    if img.layers.is_empty() {
        d.field("Layers", "<none>");
    } else {
        d.section("Layers");
        for l in &img.layers {
            let sz = std::fs::metadata(images.cas().path(l))
                .map(|m| super::output::fmt_size(m.len()))
                .unwrap_or_else(|_| "<missing>".into());
            d.item(format!("{l}  {sz}"));
        }
    }

    let c = &img.config;
    d.section("Config");
    d.sub(
        "Entrypoint",
        if c.entrypoint.is_empty() {
            "<none>".to_string()
        } else {
            c.entrypoint.join(" ")
        },
    );
    d.sub(
        "Cmd",
        if c.cmd.is_empty() {
            "<none>".to_string()
        } else {
            c.cmd.join(" ")
        },
    );
    d.sub(
        "Workdir",
        if c.working_dir.is_empty() {
            "/"
        } else {
            &c.working_dir
        },
    );
    d.sub("User", if c.user.is_empty() { "root" } else { &c.user });
    // Delonix extensions of the Dockerfile/Delonixfile (`CPUS`/`MEMORY`/`SECURITY`/
    // `HEALTHCHECK`) — omitted entirely on images that do not have them.
    d.sub_opt("CPUs", c.cpus.as_deref());
    d.sub_opt("Memory", c.memory.as_deref());
    d.sub_opt(
        "Healthcheck",
        c.healthcheck.as_ref().map(|t| t.join(" ")).as_deref(),
    );
    if !c.security.is_empty() {
        d.sub("Security", c.security.join(", "));
    }
    let declared = images.declared(img);
    d.sub_opt("Stop signal", declared.stop_signal.as_deref());
    if !declared.volumes.is_empty() {
        d.sub(
            "Volumes",
            declared
                .volumes
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    let labels: Vec<String> = declared
        .labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if !labels.is_empty() {
        d.list("Labels", &labels);
    }
    d.list("Env", &c.env);
    d.print();
}

/// `image prune` — the image half of `system prune`, on its own.
///
/// The reason it exists is the concrete one an SRE hits: wanting the disk back
/// from images alone meant running the global prune, which ALSO removes every
/// stopped container. Same sweep as `system prune` (`prune::sweep_images`), so
/// "unused" cannot come to mean two different things depending on which command
/// you typed.
fn cmd_prune(
    images: &ImageStore,
    store: &delonix_state::Store,
    force: bool,
    all: bool,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        let plan = super::prune::plan(images, store, all, false, true)?;
        println!(
            "{}",
            super::prune::listed(
                &super::po::tf(
                    "dry run — would remove {n} image(s), {b} CAS blob(s) and {l} unpacked layer(s)",
                    &[
                        ("n", &plan.images.len().to_string()),
                        ("b", &plan.blobs.to_string()),
                        ("l", &plan.layers.to_string()),
                    ],
                ),
                &plan.images,
            )
        );
        return Ok(());
    }
    // The preview only fires for `--all`, and it earns its place: the default
    // takes only untagged leftovers, while `--all` takes images someone pulled
    // on purpose and merely is not running right now.
    let preview = all.then(|| {
        super::po::t("With --all this ALSO removes TAGGED images that no container uses.")
            .to_string()
    });
    if !super::prune::confirm(
        force,
        super::po::t(
            "`image prune` removes unused images and unreferenced blobs — pass --force to confirm \
             when not on a terminal",
        ),
        preview,
        super::po::t(
            "Unused images, the CAS blobs nobody references and their unpacked layers will be \
             removed. Continue? [y/N]",
        ),
    )? {
        return Ok(());
    }
    let i = super::prune::sweep_images(images, store, all)?;
    let mut tally = super::output::Tally::done();
    tally
        .add(super::po::t("images"), i.images as u64)
        .add(super::po::t("CAS blobs"), i.blobs as u64)
        .add(super::po::t("unpacked layers"), i.layers as u64);
    super::prune::print_freed(&tally, Some(i.freed));
    // A default prune only takes the dangling images; the `ORPHAN=yes` rows of
    // `image ls` are tagged and stay. Say so, so "prune did nothing" does not
    // become a bug report for behaviour that is working as designed.
    if !all {
        let n = super::prune::unused_tagged_image_count(images, store)?;
        super::prune::hint_unused_tagged(n, "delonix image prune --all", None);
    }
    Ok(())
}

/// `image rm` — refuses while a container still references the image.
///
/// Docker refuses this ("image is being used by ... container"); this used to
/// delete it unconditionally and report success. The running container keeps
/// working (its rootfs is already materialized), so nothing looks wrong — but the
/// workload can no longer be recreated or scaled, and on an air-gapped node or
/// after the upstream tag moves, that image is simply gone. A latent outage that
/// only surfaces at the worst moment is exactly the class of silent failure this
/// engine's own invariant forbids.
fn cmd_rm(
    images: &ImageStore,
    store: &delonix_state::Store,
    reference: &str,
    force: bool,
) -> Result<()> {
    // Only a call that would really DELETE the content can strand a container.
    // Dropping one of several names leaves the image, and the record, exactly
    // where they were (#808) — asking first is what keeps the refusal honest.
    if !force && !images.removes_only_a_tag(reference)? {
        let img = images.resolve(reference)?;
        let mut users: Vec<String> = Vec::new();
        for c in store.list()? {
            // A record points at the image either by id or by any of its
            // (normalised) tags — `run` stores whatever reference the user
            // typed, bare name included.
            if container_references_image(&c.image, &img) {
                let alive = c.is_live();
                let state = if alive {
                    super::po::t("running")
                } else {
                    super::po::t("stopped")
                };
                users.push(format!("{} ({state})", c.name));
            }
        }
        if !users.is_empty() {
            return Err(Error::Invalid(super::po::tf(
 "image '{ref}' is in use by container(s): {list} — remove them first, or pass --force (the image can then no longer be used to recreate them)",
                &[("ref", reference), ("list", &users.join(", "))],
            )));
        }
    }
    let removed = images.remove(reference)?;
    delonix_node::events::emit(
        &super::util::state_root(),
        "image",
        "remove",
        &removed,
        reference,
        if force { Some("force") } else { None },
    );
    println!("{removed}");
    Ok(())
}

/// Writes a minimal OCI runtime bundle (rootfs + config.json) for `runc`/`crun`.
/// `image save` — the counterpart of `docker save`/`podman save`, and what makes
/// a registry-free deploy to ANOTHER machine possible (build here, `save`, copy,
/// `load` there). The archive is deliberately readable by all four consumers that
/// matter: `delonix image load`, `docker load`, `podman load` and `ctr images
/// import` (see [`delonix_oci::write_oci_archive`]).
///
/// The reference is written into the archive VERBATIM (not the store's first
/// tag): an image can carry several tags, and loading under a name the caller
/// never asked for is how a deploy ends up pinning the wrong thing.
fn cmd_save(images: &ImageStore, refs: &[String], output: Option<&std::path::Path>) -> Result<()> {
    use std::io::{IsTerminal, Write};
    // Every name resolved before the file is opened: a typo must not leave an
    // empty archive where a good one was.
    let mut all = Vec::new();
    for r in refs {
        all.push((images.resolve(r)?, delonix_oci::image::normalise_tag(r)));
    }
    let Some(output) = output else {
        let out = std::io::stdout();
        if out.is_terminal() {
            return Err(Error::Invalid(
                super::po::t("the archive is binary — redirect it (`> FILE`), or pass -o FILE")
                    .into(),
            ));
        }
        let mut out = std::io::BufWriter::new(out.lock());
        delonix_oci::write_oci_archives(images, &all, &mut out)?;
        return Ok(out.flush()?);
    };
    delonix_oci::write_oci_archives(images, &all, std::fs::File::create(output)?)?;
    let ref_name = all
        .into_iter()
        .map(|(_, n)| n)
        .collect::<Vec<_>>()
        .join(", ");
    // stdout is a legitimate destination (`-o /dev/stdout | gzip`) — reporting to
    // stdout there would corrupt the archive. All progress goes to stderr.
    eprintln!(
        "{}",
        super::po::tf(
            "{ref}: saved to {path}",
            &[("ref", &ref_name), ("path", &output.display().to_string())],
        )
    );
    Ok(())
}

/// `image load` — imports an archive into the local store. Accepts what
/// `docker save`/`podman save`/`delonix image save` produce (the legacy
/// `manifest.json` layout).
fn cmd_load(images: &ImageStore, input: Option<&std::path::Path>) -> Result<()> {
    use std::io::IsTerminal;
    let loaded = match input {
        Some(path) => delonix_oci::load_docker_archives(images, std::fs::File::open(path)?)?,
        None if std::io::stdin().is_terminal() => {
            return Err(Error::Invalid(
                super::po::t("no archive to read — pass -i FILE, or redirect it (`< FILE`)").into(),
            ))
        }
        None => delonix_oci::load_docker_archives(images, std::io::stdin().lock())?,
    };
    for img in loaded {
        let tags = if img.repo_tags.is_empty() {
            img.short_id()
        } else {
            img.repo_tags.join(", ")
        };
        println!("{}", super::po::tf("loaded: {tags}", &[("tags", &tags)]));
    }
    Ok(())
}

/// `image import` / `docker import` — a rootfs tar (plain or gzip, or `-` for
/// stdin) becomes a SINGLE-LAYER image with an empty config. The counterpart of
/// `export`. Delegates to `commit_flat_rootfs_from_tar`, the same primitive the
/// rootless build uses, after decompressing gzip if the magic says so.
fn cmd_import(images: &ImageStore, input: &str, reference: Option<&str>) -> Result<()> {
    use std::io::Read;
    if let Some(r) = reference {
        delonix_oci::image::check_reference(r)?;
    }
    let raw = if input == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| Error::Invalid(format!("reading the tar from stdin: {e}")))?;
        buf
    } else {
        std::fs::read(input).map_err(|e| Error::Invalid(format!("reading {input}: {e}")))?
    };
    // `commit_flat_rootfs_from_tar` wants an UNCOMPRESSED tar; a gzip stream
    // (magic 1f 8b) is inflated first, so `docker import` of a `.tar.gz` works.
    let tar_bytes = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&raw[..])
            .read_to_end(&mut out)
            .map_err(|e| Error::Invalid(format!("decompressing the gzip tar: {e}")))?;
        out
    } else {
        raw
    };
    check_tar(&tar_bytes)
        .map_err(|e| Error::Invalid(format!("import: {input} is not a tar archive: {e}")))?;
    // Docker leaves the name `<none>` when no reference is given; the engine's
    // tagging uses an empty string for that, same as a dangling commit.
    let tag = reference.unwrap_or("");
    let img = images
        .commit_flat_rootfs_from_tar(
            tar_bytes,
            Vec::new(),    // Cmd — import carries none
            Vec::new(),    // Entrypoint
            Vec::new(),    // Env
            String::new(), // WorkingDir
            String::new(), // User
            tag,
            delonix_oci::build::oci_arch(), // the host's arch
            None,                           // no HEALTHCHECK
            Vec::new(),                     // no EXPOSEd ports
            &Default::default(),
        )
        .map_err(|e| Error::Invalid(format!("import: {e}")))?;
    let tags = if img.repo_tags.is_empty() {
        img.short_id()
    } else {
        img.repo_tags.join(", ")
    };
    println!("{}", super::po::tf("imported: {tags}", &[("tags", &tags)]));
    Ok(())
}

/// Reads a tar to its end, so that a file that is not one, or was cut short, is
/// refused before it becomes an image that cannot run.
fn check_tar(bytes: &[u8]) -> std::io::Result<()> {
    if bytes.len() < 512 {
        return Err(std::io::Error::other("it is shorter than one tar record"));
    }
    for entry in tar::Archive::new(bytes).entries()? {
        std::io::copy(&mut entry?, &mut std::io::sink())?;
    }
    Ok(())
}

/// `image search` / `docker search` — queries Docker Hub's public catalog
/// (docker.io, the target `docker search` itself uses) and prints the matches.
/// Network-bound: this is the one image verb that reaches out to the internet.
fn cmd_search(term: &str, limit: usize) -> Result<()> {
    // Only the query value is user-controlled; percent-encode the few bytes that
    // would break the URL rather than pull in a dependency for one field.
    let encoded: String = term
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect();
    let page = limit.clamp(1, 100);
    let url =
        format!("https://hub.docker.com/v2/search/repositories/?query={encoded}&page_size={page}");
    let body = delonix_oci::registry::http_get(&url)
        .map_err(|e| Error::Invalid(format!("searching Docker Hub: {e}")))?;
    let json: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| Error::Invalid(format!("Docker Hub returned an unreadable response: {e}")))?;
    let results = json["results"].as_array().cloned().unwrap_or_default();
    if results.is_empty() {
        println!(
            "{}",
            super::po::tf("no image on Docker Hub matches '{term}'", &[("term", term)])
        );
        return Ok(());
    }
    println!("{:<44}{:>8}  {:<9}DESCRIPTION", "NAME", "STARS", "OFFICIAL");
    for r in results.iter().take(limit) {
        let name = r["repo_name"].as_str().unwrap_or("");
        let stars = r["star_count"].as_u64().unwrap_or(0);
        let official = if r["is_official"].as_bool().unwrap_or(false) {
            "[OK]"
        } else {
            ""
        };
        let mut desc = r["short_description"]
            .as_str()
            .unwrap_or("")
            .replace('\n', " ");
        if desc.chars().count() > 50 {
            desc = desc.chars().take(47).collect::<String>() + "...";
        }
        println!("{name:<44}{stars:>8}  {official:<9}{desc}");
    }
    Ok(())
}

/// How many refused paths an export NAMES before it stops listing them. An
/// image that gives a whole tree to its user (`COPY --chown`) has thousands;
/// the operator needs to recognise the shape of the loss, not read it.
const OWNERS_SAMPLE: usize = 3;

/// Gives a freshly exported bundle the owners its image records, and SAYS what
/// it could not write (ADR-0062).
///
/// # Why the literal ids, and why this is allowed to fail
///
/// `export_rootfs` applies the layers with `set_preserve_permissions` alone, so
/// every entry comes out owned by whoever ran the engine: measured on
/// `nginx-unprivileged:1.30.0-alpine` as uid 1000, `etc/nginx` was `1000 1000`
/// where the image's own layer sidecar says `101 0`, and `etc/shadow` `1000
/// 1000` against `0 42`. The bundle said nothing about it.
///
/// The ids written here are the image's LITERAL ids, because the `config.json`
/// this command generates declares no `uidMappings`/`gidMappings` (measured:
/// `linux` carries only `namespaces`, `maskedPaths`, `readonlyPaths`,
/// `resources`, and no `user` namespace) — so `runc` reads the rootfs in the
/// INITIAL id space, and `101` is the only number that means what the image
/// meant. Going through the `__chownidx` re-exec instead, as a build does, would
/// write the host subuid `100100`: just as wrong for this `config.json`, and it
/// would hand the operator a bundle directory their own uid cannot delete.
///
/// So this asks the kernel rather than guessing from `geteuid()`: a real-root
/// engine writes `101`/`42` and the bundle is faithful; a rootless one is
/// refused and the operator is told, by path, what the rootfs does not carry.
/// Never fatal — the bundle is still worth having for inspection, for a repack,
/// or to be chowned by root later, and most images record no non-root owner at
/// all, in which case this is silent.
///
/// # What it costs, measured
///
/// `image_owners` goes through `ensure_layers`, so an export of an image that
/// was only ever PULLED now also unpacks it into the layer cache: on a fresh
/// store, `alpine:latest` went from 3.8 MiB after the pull to 13 MiB after the
/// export (`layers/` empty → one layer directory plus its owners and modes
/// sidecars), beside the 8.7 MiB bundle. One unpacked copy, once per image, not
/// per export — and it is the same extraction the next `container run` of that
/// image needs anyway.
///
/// The cheaper route would be to read the owners out of the CAS blobs without
/// unpacking, and it was not taken: `image_owners` is the index a CONTAINER of
/// this image gets (per path, the topmost layer holding it decides), so going
/// through it is what makes the bundle's ownership agree with what
/// `container run` would give. A second reader of the same data is a second
/// thing to keep in agreement with that.
fn report_bundle_owners(
    images: &ImageStore,
    img: &delonix_oci::image::Image,
    rootfs: &std::path::Path,
    rootless: bool,
) {
    let owners = match images.image_owners(img) {
        Ok(o) => o,
        // The export itself succeeded; what failed is reading what the image
        // gives away. Say that, rather than imply the rootfs is faithful.
        Err(e) => {
            eprintln!(
                "{}",
                super::po::tf(
                    "warning: the owners this image records could not be read ({err}) — the bundle's rootfs ownership is unverified",
                    &[("err", &e.to_string())],
                )
            );
            return;
        }
    };
    if owners.is_empty() {
        return;
    }
    let written = super::mapped::apply_owners(rootfs, &owners);
    // Nothing refused AND nothing written: this tree holds none of the paths the
    // index names (every one whited out by a later layer, or behind a symlink).
    // There is no loss to report and no work to announce — "0 paths given the
    // owners" would be a claim about an empty set.
    if written.refused.is_empty() && written.applied == 0 {
        return;
    }
    if written.refused.is_empty() {
        println!(
            "{}",
            super::po::tf(
                "rootfs: {n} paths given the owners the image records",
                &[("n", &written.applied.to_string())],
            )
        );
        return;
    }
    eprintln!(
        "{}",
        super::po::tf(
            "warning: this rootfs does NOT carry the owners the image records — {n} of {total} paths could not be chowned (no privilege for those ids); they belong to you instead",
            &[
                ("n", &written.refused.len().to_string()),
                ("total", &owners.len().to_string()),
            ],
        )
    );
    for o in written.refused.iter().take(OWNERS_SAMPLE) {
        eprintln!("  {} {} {}", o.uid, o.gid, o.path.display());
    }
    if written.refused.len() > OWNERS_SAMPLE {
        eprintln!(
            "{}",
            super::po::tf(
                "  ... and {n} more",
                &[("n", &(written.refused.len() - OWNERS_SAMPLE).to_string())],
            )
        );
    }
    if rootless {
        eprintln!(
            "{}",
            super::po::t(
                "  config.json carries this user's uid/gid mappings (--rootless): runc/crun run it without root."
            )
        );
    } else {
        eprintln!(
            "{}",
            super::po::t(
                "  config.json declares no uid/gid mappings, so runc reads these ids literally. Export with --rootless for a bundle that carries them."
            )
        );
    }
}

fn cmd_export(
    images: &ImageStore,
    reference: &str,
    dir: &std::path::Path,
    rootless: bool,
) -> Result<()> {
    let img = resolve_or_pull(images, reference)?;
    std::fs::create_dir_all(dir)
        .map_err(|e| Error::Invalid(format!("mkdir {}: {e}", dir.display())))?;
    let rootfs = dir.join("rootfs");
    images.export_rootfs(&img, &rootfs)?;
    report_bundle_owners(images, &img, &rootfs, rootless);
    let args = effective_command(&img, &[]);
    let args = if args.is_empty() {
        vec!["/bin/sh".to_string()]
    } else {
        args
    };
    let cwd = if img.config.working_dir.is_empty() {
        "/".to_string()
    } else {
        img.config.working_dir.clone()
    };
    let spec = build_runtime_spec(args, img.config.env.clone(), cwd, rootless)?;
    let cfg = dir.join("config.json");
    let json = serde_json::to_vec_pretty(&spec)
        .map_err(|e| Error::Invalid(format!("{}: {e}", super::po::t("serializing OCI spec"))))?;
    std::fs::write(&cfg, json).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("writing {path}", &[("path", &cfg.display().to_string())])
        ))
    })?;
    println!(
        "{}",
        super::po::tf(
            "OCI bundle at {dir}",
            &[("dir", &dir.display().to_string())],
        )
    );
    println!(
        "{}",
        super::po::tf(
            "run with:  runc run -b {dir} delonix-oci",
            &[("dir", &dir.display().to_string())],
        )
    );
    Ok(())
}

/// Builds a **conformant OCI-runtime** `config.json` from the `oci-spec`
/// canonical types (instead of the previous hand-written JSON, which was incomplete).
/// PURE — no IO — so it can be validated by a round-trip test against
/// `oci_spec::runtime::Spec` itself.
///
/// It differs from the previous minimal bundle in three points that made it **non-functional**
/// with `runc`/`crun` (not just non-conformant):
/// 1. **`mounts`** — before there were NONE. Without `/proc`, `/sys`, `/dev/pts`,
///    `/dev/shm`, `/dev/mqueue` the container started without `/proc` and most
///    workloads broke. Now uses the `runc spec` standard set.
/// 2. **Capabilities** — before only `bounding` was defined, so the process (uid 0)
///    ended up with an empty EFFECTIVE set (neither `chown` nor bind <1024). Now the
///    same set goes to bounding+effective+permitted; inheritable/ambient empty
///    (least privilege, consistent with `noNewPrivileges`).
/// 3. **`maskedPaths`/`readonlyPaths`** — standard hardening (`/proc/kcore`, …)
///    that the previous bundle omitted entirely.
fn build_runtime_spec(
    args: Vec<String>,
    env: Vec<String>,
    cwd: String,
    rootless: bool,
) -> Result<Spec> {
    let mkerr = |what: &'static str| {
        move |e: oci_spec::OciSpecError| Error::Invalid(format!("{what}: {e}"))
    };

    // The same capability posture as the previous bundle, but applied to the three
    // sets that make it EFFECTIVE (not just the `bounding` ceiling).
    let caps: std::collections::HashSet<Capability> = [
        Capability::Chown,
        Capability::DacOverride,
        Capability::Fowner,
        Capability::Setgid,
        Capability::Setuid,
        Capability::NetBindService,
    ]
    .into_iter()
    .collect();
    let capabilities = LinuxCapabilitiesBuilder::default()
        .bounding(caps.clone())
        .effective(caps.clone())
        .permitted(caps)
        .inheritable(std::collections::HashSet::new())
        .ambient(std::collections::HashSet::new())
        .build()
        .map_err(mkerr("capabilities"))?;

    let process = ProcessBuilder::default()
        .terminal(false)
        .user(User::default()) // uid 0 / gid 0 — as before
        .args(args)
        .env(env)
        .cwd(cwd)
        .capabilities(capabilities)
        .no_new_privileges(true)
        .build()
        .map_err(mkerr("process"))?;

    let root = RootBuilder::default()
        .path("rootfs")
        .readonly(false)
        .build()
        .map_err(mkerr("root"))?;

    // Standard namespaces/masked/readonly-paths of the `runc spec` — the
    // conformance target. (Includes an isolated network namespace, like the `runc spec`;
    // whoever wants host networking edits the `config.json`.)
    // GAP-RT-3: carry THIS engine's own syscall allowlist as an OCI seccomp
    // profile. The engine enforces seccomp in its own init, but an exported
    // bundle is run by `runc`/`crun`, which take the policy from `config.json` —
    // without this the bundle ran with NO seccomp at all. default-deny
    // (`SCMP_ACT_ERRNO`) + allow exactly the engine's own list, resolved to names
    // from the same table `syscall_number` uses, so the bundle and the engine
    // enforce the SAME policy (no drift, no vendored upstream profile). The
    // architectures are the export host's (x86_64 + its 32-bit compat); a bundle
    // for another arch is a documented follow-up.
    let allow_rule = LinuxSyscallBuilder::default()
        .names(
            delonix_linux::allowed_syscall_names()
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
        .action(LinuxSeccompAction::ScmpActAllow)
        .build()
        .map_err(mkerr("seccomp syscall rule"))?;
    let seccomp = LinuxSeccompBuilder::default()
        .default_action(LinuxSeccompAction::ScmpActErrno)
        .architectures(vec![Arch::ScmpArchX86_64, Arch::ScmpArchX86])
        .syscalls(vec![allow_rule])
        .build()
        .map_err(mkerr("seccomp"))?;

    // GAP-RT-2: a ROOTLESS bundle adds a user namespace and this user's id
    // mappings, so `runc`/`crun` run it without root (as-is the bundle has no
    // mappings and runc refuses it rootless, "requires user namespaces"). The
    // mapping mirrors the engine's OWN rootless map (`write_userns_maps`):
    // container 0 -> our euid (1 id), then container 1.. -> the delegated subuids
    // (`USERNS_UID_BASE`), so container root is an unprivileged host uid. The
    // mappings are specific to this user; a root bundle is still the default.
    let mut namespaces = get_default_namespaces();
    let mut linux_builder = LinuxBuilder::default();
    if rootless {
        namespaces.push(
            LinuxNamespaceBuilder::default()
                .typ(LinuxNamespaceType::User)
                .build()
                .map_err(mkerr("user namespace"))?,
        );
        // SAFETY: geteuid/getegid have no preconditions and cannot fail.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        // The REAL subid bases for this user (from /etc/subuid|subgid), mirroring
        // `write_userns_maps` — not a fixed 100000, which only matched the first
        // account and left every other tenant's bundle unmappable. UID/GID may
        // differ.
        let (ubase, gbase) = delonix_linux::rootless_subid_bases();
        let sub_range = delonix_linux::USERNS_RANGE - 1; // container 1..RANGE
        let id_maps = |root_host: u32, base: u32| -> Result<Vec<_>> {
            Ok(vec![
                LinuxIdMappingBuilder::default()
                    .container_id(0u32)
                    .host_id(root_host)
                    .size(1u32)
                    .build()
                    .map_err(mkerr("id mapping"))?,
                LinuxIdMappingBuilder::default()
                    .container_id(1u32)
                    .host_id(base)
                    .size(sub_range)
                    .build()
                    .map_err(mkerr("id mapping"))?,
            ])
        };
        linux_builder = linux_builder
            .uid_mappings(id_maps(euid, ubase)?)
            .gid_mappings(id_maps(egid, gbase)?);
    }
    let linux = linux_builder
        .namespaces(namespaces)
        .masked_paths(get_default_maskedpaths())
        .readonly_paths(get_default_readonly_paths())
        .seccomp(seccomp)
        .build()
        .map_err(mkerr("linux"))?;

    SpecBuilder::default()
        // Match the runtime-spec version `runc`/`crun` themselves emit (`runc spec`
        // on 1.5.2 → "1.3.0"). The old "1.0.2" made modern OCI tooling
        // (`oci-runtime-tool validate`, which only handles the current spec) refuse
        // the bundle outright, even though its shape was conformant. GAP-RT-1.
        .version("1.3.0")
        .hostname("delonix")
        .root(root)
        .process(process)
        .mounts(get_default_mounts())
        .linux(linux)
        .build()
        .map_err(mkerr("spec"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OCI-runtime conformance of the exported bundle: serializes and **deserializes
    /// again** through the canonical `oci_spec::runtime::Spec` — if our JSON
    /// diverged from the schema, the round-trip would fail here.
    #[test]
    fn bundle_exportado_e_conformante_oci_runtime() {
        let spec = build_runtime_spec(
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo hi".to_string(),
            ],
            vec!["PATH=/usr/bin".to_string()],
            "/work".to_string(),
            false,
        )
        .expect("build spec");

        let json = serde_json::to_vec(&spec).expect("serialize");
        let parsed: Spec =
            serde_json::from_slice(&json).expect("round-trip through the canonical type");

        // GAP-RT-2: the default (non-rootless) bundle has NO user namespace and
        // NO id mappings — it is a real-root bundle.
        {
            let linux = parsed.linux().as_ref().expect("linux");
            assert!(
                !linux
                    .namespaces()
                    .as_ref()
                    .unwrap()
                    .iter()
                    .any(|n| n.typ() == LinuxNamespaceType::User),
                "default bundle must not have a user namespace"
            );
            assert!(linux.uid_mappings().is_none(), "default: no uid mappings");
        }

        // GAP-RT-2: a --rootless bundle DOES carry the user namespace + mappings
        // (container root -> our euid, then the delegated subuids).
        let rootless_spec =
            build_runtime_spec(vec!["/bin/sh".to_string()], vec![], "/".to_string(), true)
                .expect("rootless spec");
        let rlinux = rootless_spec.linux().as_ref().expect("linux");
        assert!(
            rlinux
                .namespaces()
                .as_ref()
                .unwrap()
                .iter()
                .any(|n| n.typ() == LinuxNamespaceType::User),
            "--rootless must add the user namespace"
        );
        let umaps = rlinux.uid_mappings().as_ref().expect("uid mappings");
        assert!(
            umaps.iter().any(|m| m.container_id() == 0 && m.size() == 1),
            "container uid 0 maps to a single host uid (ours)"
        );
        assert!(
            umaps
                .iter()
                .any(|m| m.container_id() == 1
                    && m.host_id() == delonix_linux::rootless_subid_bases().0),
            "container uid 1.. maps to the delegated subuids (the user's real base)"
        );
        assert!(
            rlinux.gid_mappings().is_some(),
            "--rootless: gid mappings present"
        );

        // ociVersion present and the version `runc`/`crun` emit (GAP-RT-1).
        assert_eq!(parsed.version(), "1.3.0");

        // GAP-RT-3: the bundle carries a seccomp profile (default-deny + the
        // engine's own allowlist), so a `runc`/`crun` run is not unconfined.
        let seccomp = parsed
            .linux()
            .as_ref()
            .and_then(|l| l.seccomp().as_ref())
            .expect("bundle must carry a seccomp profile (GAP-RT-3)");
        assert_eq!(
            seccomp.default_action(),
            LinuxSeccompAction::ScmpActErrno,
            "default-deny: anything not in the allowlist returns ERRNO"
        );
        let allowed: Vec<String> = seccomp
            .syscalls()
            .as_ref()
            .expect("syscall rules")
            .iter()
            .filter(|s| s.action() == LinuxSeccompAction::ScmpActAllow)
            .flat_map(|s| s.names().clone())
            .collect();
        for essential in ["read", "write", "execve", "openat"] {
            assert!(
                allowed.iter().any(|n| n == essential),
                "the bundle's allowlist must contain the essential syscall {essential}"
            );
        }

        // The central FIX: standard mounts present — in particular `/proc`, without which
        // the container started broken. Before this commit there were no mounts at all.
        let mounts = parsed.mounts().as_ref().expect("mounts");
        assert!(
            mounts
                .iter()
                .any(|m| m.destination() == std::path::Path::new("/proc")),
            "bundle must mount /proc (this was the gap that made it non-functional)"
        );
        assert!(
            mounts.len() >= 5,
            "runc's default mount set (proc/sys/dev/pts/shm/…)"
        );

        // Process: args/env/cwd propagated and EFFECTIVE capabilities (not just bounding).
        let proc = parsed.process().as_ref().expect("process");
        assert_eq!(proc.args().as_ref().unwrap()[0], "/bin/sh");
        assert_eq!(proc.cwd(), std::path::Path::new("/work"));
        assert_eq!(proc.no_new_privileges(), Some(true));
        let caps = proc.capabilities().as_ref().expect("capabilities");
        let eff = caps.effective().as_ref().expect("effective caps");
        assert!(
            eff.contains(&Capability::NetBindService),
            "capabilities must go into the EFFECTIVE set, not just the bounding set"
        );

        // Standard hardening that the previous bundle omitted.
        let linux = parsed.linux().as_ref().expect("linux");
        assert!(!linux.masked_paths().as_ref().expect("masked").is_empty());
        assert!(!linux.namespaces().as_ref().expect("namespaces").is_empty());
    }

    fn tagged_image(id: &str, tags: &[&str]) -> delonix_oci::Image {
        delonix_oci::Image {
            id: id.to_string(),
            repo_tags: tags.iter().map(|t| t.to_string()).collect(),
            layers: vec![],
            config: delonix_oci::ImageConfig::default(),
            created_unix: 0,
        }
    }

    /// The bug found while validating the `image ls` ORPHAN column: a
    /// container created as `container run alpine ...` (no explicit tag)
    /// stores `image: "alpine"`, which used to never match a `repo_tags`
    /// entry like `"alpine:latest"` — before this fix, `image remove
    /// alpine:latest` silently untagged an image a live container still
    /// depended on.
    #[test]
    fn container_references_image_normalizes_the_bare_name() {
        let img = tagged_image("sha256:abc", &["alpine:latest"]);
        assert!(container_references_image("alpine", &img));
        assert!(container_references_image("alpine:latest", &img));
        assert!(!container_references_image("alpine:3.19", &img));
    }

    #[test]
    fn container_references_image_by_id_or_bare_digest() {
        let img = tagged_image("sha256:abc", &[]);
        assert!(container_references_image("sha256:abc", &img));
        assert!(container_references_image("abc", &img));
        assert!(!container_references_image("sha256:def", &img));
    }

    /// `BUILD_FIELDS` must list EXACTLY the keys `BuildSpec` serialises — no
    /// `deny_unknown_fields` protects the nested guard, so a field added to
    /// `BuildSpec` without being added here would start getting swallowed by the
    /// warning, and a stale entry would quietly accept a key the struct dropped.
    /// Every field serialises (none carries `skip_serializing_if`), so a round
    /// trip pins the hot table to the struct — the discipline
    /// `reconciled_fields_match_the_hot_table` keeps for ObjectStorage.
    #[test]
    fn build_fields_match_the_build_spec() {
        let b: BuildSpec = serde_yaml::from_str(
            "context: .\nfile: Dockerfile\ntag: img:latest\nbuildArgs: [FOO=bar]\nnoCache: true\nsecrets: []\nplatform: linux/amd64\ntarget: builder\n",
        )
        .unwrap();
        let serde_yaml::Value::Mapping(m) = serde_yaml::to_value(&b).unwrap() else {
            panic!("a BuildSpec serialises as a mapping");
        };
        let mut keys: Vec<String> = m
            .keys()
            .filter_map(|k| k.as_str().map(str::to_string))
            .collect();
        keys.sort_unstable();
        let mut expected: Vec<String> = BUILD_FIELDS.iter().map(|s| s.to_string()).collect();
        expected.sort_unstable();
        assert_eq!(keys, expected);
    }

    fn image_doc(build_block: &str) -> ManifestDoc {
        serde_yaml::from_str(&format!(
            "apiVersion: delonix.io/v1\nkind: Image\nmetadata: {{ name: web }}\nspec:\n  build:\n{build_block}"
        ))
        .unwrap()
    }

    /// A typo inside `build:` is CAUGHT (not swallowed as the top-level guard
    /// did), and a block with only legitimate keys emits nothing. The counter is
    /// a monotonic global shared with other tests, so the detection asserts a
    /// strict increase (safe under parallelism); the "no warning" half is proven
    /// by `build_fields_match_the_build_spec`, never by an equality on the count.
    #[test]
    fn a_typo_in_the_build_block_is_detected() {
        let before = manifest::unknown_field_warnings();
        warn_unknown_nested(&image_doc(
            "    context: .\n    tag: img:latest\n    platfrom: linux/arm64\n",
        ));
        assert!(
            manifest::unknown_field_warnings() > before,
            "a typo inside build: must be warned about"
        );
    }
}
