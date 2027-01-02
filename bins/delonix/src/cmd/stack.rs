//! `delonix stack` — applies ALL the Kinds of a manifest at once
//! (`Network`/`Volume`/`Image`/`Vm`/`Container`), in the right order by
//! name dependency (networks/volumes/images before whoever references them).
//!
//! **Fail-fast, no transactionality**: stops at the first error; whatever was
//! already applied before the error STAYS applied (there is no rollback) — same
//! "ensure present" semantics documented in `cmd::manifest`.

use super::kinds as k;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use delonix_model::Result;
use serde::Deserialize;

use super::manifest;
use super::reconcile::{self, Action, Change};

/// The stack that owns the resources of a manifest, in order of precedence:
/// `--name`, the `metadata.name` of a `kind: Stack` in the file, then the
/// manifest's parent DIRECTORY name.
///
/// The directory is **canonicalized first**, and that is not a detail. `compose`
/// shipped exactly this bug: `default_project_name` collapsed every project to
/// `"default"` for a relative path, so `compose down -v` in one project could
/// delete another project's volume. Worse, the test that should have caught it
/// encoded the bug — it only ever passed ABSOLUTE paths, while the real
/// invocation is always relative (`-f delonix-manifest.yaml`).
///
/// Falls back to `default` only when there is genuinely no directory name to
/// take (the filesystem root), never as the result of a path shape.
pub(crate) fn stack_name(path: &Path, explicit: Option<&str>) -> String {
    if let Some(n) = explicit.filter(|n| !n.trim().is_empty()) {
        return n.trim().to_string();
    }
    if let Some(n) = stack_kind_name(path) {
        return n;
    }
    // A manifest on stdin belongs to the directory it is applied from.
    let file = match path == Path::new("-") {
        true => std::env::current_dir().map(|d| d.join("-")),
        false => std::fs::canonicalize(path),
    };
    file.ok()
        .and_then(|p| {
            p.parent()
                .and_then(|d| d.file_name())
                .and_then(|d| d.to_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "default".to_string())
}

/// The `metadata.name` of a `kind: Stack` document, read from the RAW file.
///
/// It has to be read raw: `manifest::load` expands a Stack into its children and
/// the Stack document itself does not survive, so by the time anything else sees
/// the manifest the name is gone.
fn stack_kind_name(path: &Path) -> Option<String> {
    let text = manifest::read_source(path).ok()?;
    for doc in serde_yaml::Deserializer::from_str(&text) {
        let v = serde_yaml::Value::deserialize(doc).ok()?;
        let kind = v.get("kind")?.as_str().unwrap_or_default();
        if manifest::canonical_kind(kind) == k::STACK {
            return v.get("metadata")?.get("name")?.as_str().map(str::to_string);
        }
    }
    None
}

#[derive(Subcommand)]
pub enum StackCmd {
    /// Initializes a COMPLETE project: Delonixfile + manifest + cluster + README.
    ///
    /// Files ALREADY FILLED IN (images included), ready to use without
    /// editing anything.
    ///
    /// ADOPTS an existing, non-empty project instead: with a template, only the build/CI glue
    /// (Dockerfile, compose.yaml, CI/CD, SonarQube, CONTRIBUTING.md) is written, the project's own
    /// code is never touched — a warning follows, since the Dockerfile and compose.yaml still
    /// assume the template's own file layout.
    ///
    /// The project is left as a git repository on `main`, with one commit
    /// holding everything it was just given — so the next step is adding a
    /// remote and pushing, not four commands of setup. Skipped inside an
    /// existing work tree (a monorepo subdirectory), over an existing
    /// `.git`, and when adopting a project that already has a history.
    Init {
        /// Project directory (default: the current one).
        #[arg(value_hint = clap::ValueHint::DirPath, default_value = ".")]
        dir: PathBuf,
        /// Project name (default: the directory name).
        #[arg(long)]
        name: Option<String>,
        /// Image to use. Omit = fills in with the default image.
        #[arg(long, add = clap_complete::engine::ArgValueCandidates::new(super::complete::images))]
        image: Option<String>,
        /// Overwrites already existing files.
        #[arg(long)]
        force: bool,
        /// Generates a complete PROJECT for a stack (e.g. `fastapi`) with best practices,
        /// instead of the generic scaffold. `--template list` shows the available ones.
        #[arg(long, short = 't', add = clap_complete::engine::ArgValueCandidates::new(super::complete::templates))]
        template: Option<String>,
        /// Version parameter some templates read — an image tag, a framework
        /// version, or a toolchain version, depending on the template; the
        /// exact accepted form is documented in that template's own README.
        /// Refused with a clear error on a template that has none.
        #[arg(short = 'v', long = "template-version")]
        template_version: Option<String>,
        /// After generating a template, brings its compose.yaml up (`delonix compose up`) and waits until it is healthy.
        #[arg(long)]
        up: bool,
        #[command(flatten)]
        edge: super::scaffold::EdgeArgs,
    },
    /// Applies all the manifest Kinds (Network → Volume → Image → Vm → Container).
    Apply {
        /// Stack name (the owner stamped on every resource). Default: a `kind: Stack`'s name, else the manifest's directory.
        #[arg(long)]
        name: Option<String>,
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Don't apply anything — print the full manifest with every default
        /// filled in, then plan it against the machine and refuse what `apply`
        /// would refuse, with the same exit (like `kubectl apply
        /// --dry-run=server -o yaml`). A resource another stack owns exits 5
        /// (DX-5601). Nothing is applied; `manifest render` is the offline view.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Authorize DESTROYING and recreating a resource whose change does not
        /// converge live: `--replace <Kind>/<name>` (repeatable), or
        /// `--replace all`. Without it, `apply` refuses and changes nothing.
        /// A `<Kind>/<name>` also recreates that resource when the plan shows
        /// no change for it (a field the plan does not compare, like `env`).
        #[arg(long = "replace", value_name = "KIND/NAME")]
        replace: Vec<String>,
        /// Authorize STOPPING and starting a resource whose change converges
        /// only across a reboot, keeping its disk (ADR-0012): `--reboot
        /// <Kind>/<name>` (repeatable), or `--reboot all`. Without it, `apply`
        /// refuses and changes nothing. A stopped VM needs no authorisation.
        #[arg(long = "reboot", value_name = "KIND/NAME")]
        reboot: Vec<String>,
        /// Also REMOVE what this stack owns and the manifest no longer declares.
        /// Never happens without this flag.
        #[arg(long = "prune")]
        prune: bool,
        /// Apply only if this is still the plan: the `planDigest` of each change
        /// from `stack plan -o json` (repeatable). A change whose digest,
        /// recomputed now, is not among them is a stale plan — refused before
        /// anything is written.
        #[arg(long = "plan-digest", value_name = "DIGEST")]
        plan_digest: Vec<String>,
        /// Apply a saved plan from `stack plan -o json`: its change digests gate the apply exactly as `--plan-digest` (ADR-0088 A5). `-f` stays the input.
        #[arg(long = "plan", value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
        plan: Option<PathBuf>,
    },
    /// Removes everything this stack owns (by the `delonix.io/stack` label).
    ///
    /// A resource created by hand, or belonging to another stack, is never
    /// touched. Removal happens in the REVERSE of the creation order, so a
    /// network is not pulled from under the containers still attached to it.
    Destroy {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Stack name. Default: a `kind: Stack`'s name, else the manifest's directory.
        #[arg(long)]
        name: Option<String>,
        /// List what would be removed, and remove nothing.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Remove what this stack owns and the manifest no longer declares.
    ///
    /// The pruning half of `apply --prune`, on its own: nothing is created,
    /// nothing is converged, and a resource whose declaration is still in the
    /// file is left exactly as it is. The use it exists for is the one
    /// `apply --prune` cannot serve — dropping a resource from the manifest and
    /// collecting it WITHOUT re-running everything else the stack declares.
    ///
    /// Ownership is the `delonix.io/stack` label, same as `destroy`: a resource
    /// created by hand, or belonging to another stack, is never a candidate.
    ///
    /// Like `destroy` — and unlike `container prune`/`vm prune` — this asks
    /// nothing at a terminal. The manifest is the authorization: what goes is
    /// exactly what you deleted from a file you wrote. `--dry-run` is the
    /// preview.
    Prune {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Stack name (owner of the resources). Default: a `kind: Stack`'s name,
        /// else the manifest's directory.
        #[arg(long)]
        name: Option<String>,
        /// List what would be removed, and remove nothing.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Shows what an `apply` WOULD change, without changing anything.
    ///
    /// Compares the manifest against the machine and against the last spec this
    /// stack applied (a three-way diff, so a field a human set by hand is left
    /// alone while a field removed from the manifest is reverted). With the
    /// manifest unchanged, whatever it prints IS drift.
    Plan {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Stack name (owner of the resources). Default: a `kind: Stack`'s name,
        /// else the manifest's directory.
        #[arg(long)]
        name: Option<String>,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
        /// Exit 2 when there are changes, 5 when the plan holds a conflict
        /// `stack apply` would refuse (0 = none, 1 = error) — the
        /// `terraform plan -detailed-exitcode` contract, for a CI drift gate.
        #[arg(long = "detailed-exitcode")]
        detailed_exitcode: bool,
        /// Plan what `stack apply --prune` would do: what this stack owns and
        /// the manifest no longer declares counts as a change, to remove.
        /// Without it, it is listed as KEPT — `apply` removes nothing without
        /// `--prune` — and does not count for `--detailed-exitcode`.
        #[arg(long = "prune")]
        prune: bool,
        /// Print WHICH fields the plan compares, per Kind, and exit. Answers
        /// "why is my change not showing up?" without reading the source.
        #[arg(long = "fields")]
        fields: bool,
    },
    /// List the structure the manifest composes, and whether each resource exists.
    ///
    /// Containers, volumes, networks, ... — the tabular summary of
    /// `describe`.
    Ls {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
    /// Stack detail in `kubectl describe` style.
    ///
    /// Each resource DECLARED in the manifest and whether or not it is present
    /// on the machine.
    ///
    /// **The stack has no state of its own** — there is no registry of "stacks", only
    /// a manifest and the resources it creates. That is why this `describe` always
    /// starts from the file and goes to confirm each resource against the respective
    /// store, instead of inventing a new registry that would drift out of sync (the
    /// same reason `cluster ls` derives its state from the container labels).
    ///
    /// The column that matters is PRESENCE: an `apply` is fail-fast and without
    /// rollback, so a half-applied stack is a normal state and this is exactly
    /// what it shows.
    Describe {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
    /// Blocks until every declared resource is present and, where it has one, healthy.
    ///
    /// The command an `apply` in CI is missing: `apply` returns as soon as it has
    /// created things, which is not the same as the stack working. Exits non-zero
    /// on timeout, naming exactly what did not come up.
    Wait {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Give up after this many seconds (default 120).
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// Validates the manifest WITHOUT touching anything (dry-run).
    ///
    /// Resolves the cross-references (`Container.network`/`.volumes`,
    /// `Vm.network`, `Ingress/Egress.target`) against what the manifest
    /// declares PLUS what already exists in the stores. Exits with an error if
    /// any reference is left unresolved — it is the safety net against an
    /// `apply` that would only fail halfway through (fail-fast, no rollback).
    Validate {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Fail (exit != 0) when a field was ignored, instead of only warning about it — for CI.
        #[arg(long)]
        strict: bool,
    },
    /// Re-apply a recorded revision (ADR-0019).
    ///
    /// A rollback IS an apply: it replays the manifest of revision N through the
    /// same path a normal apply takes, and gets a revision of its own. It is not
    /// a time machine, and the differences are printed before anything runs —
    /// what was created after N stays unless `--prune`, and a resource whose
    /// contents no manifest describes comes back empty. That last one is
    /// REFUSED until named with `--accept-partial` (ADR-0143 D2).
    Rollback {
        /// Revision to replay. `stack history` lists them.
        #[arg(long, value_name = "N")]
        to: u32,
        /// Stack name. Default: a `kind: Stack`'s name, else the manifest's directory.
        #[arg(long)]
        name: Option<String>,
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Show the plan and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Authorize destroying and recreating a resource whose change does not converge live — same meaning as in `apply`.
        #[arg(long, value_name = "KIND/NAME")]
        replace: Vec<String>,
        /// Authorize stopping and starting a resource whose change converges only across a reboot — same meaning as in `apply`.
        #[arg(long, value_name = "KIND/NAME")]
        reboot: Vec<String>,
        /// Accept that this resource comes back WITHOUT its contents. One per resource, by name: there is no `all` (ADR-0143 D2).
        #[arg(long, value_name = "KIND/NAME")]
        accept_partial: Vec<String>,
        /// Also REMOVE what this stack owns and the replayed revision does not declare — this is what makes a rollback actually undo a creation.
        #[arg(long)]
        prune: bool,
    },
    /// What this stack applied, and when (ADR-0019).
    ///
    /// One revision per `apply` that asked for a change, failed ones included
    /// and marked — after an incident the question is what the machine was
    /// ASKED to do, not what it managed to do. An apply with nothing to change
    /// (what left the manifest, without `--prune`, is kept) writes none.
    /// `--show <n>` prints that revision's rendered manifest.
    ///
    /// This is a RECORD, never a source of truth: nothing here is read to decide
    /// what exists. Delete `<root>/stacks/` and every other stack command keeps
    /// working — only the history is lost.
    History {
        /// Stack name. Default: a `kind: Stack`'s name, else the manifest's directory.
        #[arg(long)]
        name: Option<String>,
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Print the rendered manifest of revision N instead of the list.
        #[arg(long, value_name = "N")]
        show: Option<u32>,
        /// Output format: `table` (default) or `json` (ADR-0005) — `json` carries the FULL error of a failed revision, which the table truncates.
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
    },
}

pub fn run(action: StackCmd) -> Result<()> {
    if let StackCmd::Init {
        dir,
        name,
        image,
        force,
        template,
        template_version,
        up,
        edge,
    } = action
    {
        return init_for(
            super::scaffold::Target::Stack,
            dir,
            name,
            image,
            force,
            template,
            template_version,
            up,
            edge,
        );
    }
    match action {
        // Handled at the top of `run` (it does a `return`).
        StackCmd::Init { .. } => unreachable!("handled above"),
        StackCmd::Apply {
            name,
            file,
            dry_run,
            replace,
            reboot,
            prune,
            plan_digest,
            plan,
        } => {
            let mut digests = plan_digest;
            if let Some(plan_file) = plan {
                digests.extend(digests_from_plan_file(&plan_file)?);
            }
            apply(file, name, dry_run, replace, reboot, prune, digests)
        }
        StackCmd::Plan {
            file,
            name,
            output,
            detailed_exitcode,
            prune,
            fields,
        } => plan_cmd(file, name, output, detailed_exitcode, prune, fields),
        StackCmd::Destroy {
            file,
            name,
            dry_run,
        } => destroy(file, name, dry_run),
        StackCmd::Prune {
            file,
            name,
            dry_run,
        } => prune_cmd(file, name, dry_run),
        StackCmd::Wait { file, timeout } => wait(file, timeout),
        StackCmd::Ls { file } => ls(file),
        StackCmd::Describe { file } => describe(file),
        StackCmd::Validate { file, strict } => validate(file, strict),
        StackCmd::History {
            name,
            file,
            show,
            output,
        } => history(name, file, show, output),
        StackCmd::Rollback {
            to,
            name,
            file,
            dry_run,
            replace,
            reboot,
            accept_partial,
            prune,
        } => rollback(
            to,
            name,
            file,
            dry_run,
            replace,
            reboot,
            accept_partial,
            prune,
        ),
    }
}

// The stack Kinds and what each one is — including the apply ORDER, which Kinds
// CONVERGE and which stay ensure-present — live in `cmd::kinds`, one row per
// Kind. They were three constants here, written and maintained apart, and they
// drifted: `super::kinds::stack_kinds`/`converges`/`has_teardown` read the same
// row, so they cannot any more. The doc-comment on that module has the measured
// symptoms.

/// Per-resource set of fields another actor owns, keyed exactly as the reconciler
/// keys a resource — `(kind, name)` — so the diff can leave them alone (ADR-0088
/// A5, `reconcile::IGNORE_FIELDS`). Sparse: a resource with no such annotation has
/// no entry, which the planner reads as «ignore nothing», the pre-annotation case.
pub(crate) type IgnoreFields =
    std::collections::BTreeMap<(String, String), std::collections::BTreeSet<String>>;

/// Everything the manifest asks for, in the reconciler's comparable form, plus the
/// per-resource ignore-fields map derived from the same documents.
pub(crate) fn desired_of(
    docs: &[manifest::ManifestDoc],
) -> Result<(Vec<reconcile::Desired>, IgnoreFields)> {
    let mut out = Vec::new();
    let mut ignore = IgnoreFields::new();
    for kind in super::kinds::stack_kinds() {
        for doc in manifest::of_kind(docs, kind) {
            let d = match kind {
                k::RUNTIME_POLICY => super::policy::desired(doc)?,
                k::CONTAINER => super::container::desired(doc)?,
                k::VOLUME => super::volume::desired(doc)?,
                k::OBJECT_STORAGE => super::objectstorage::desired(doc)?,
                k::NETWORK => super::network::desired(doc)?,
                k::NETWORK_ROUTE => super::netroute::desired(doc)?,
                k::SECRET => super::secret::desired(doc)?,
                k::CONFIG => super::config_kind::desired(doc)?,
                k::PIPELINE => super::pipeline::desired(doc)?,
                k::COMPUTE_PLACEMENT => super::compute_placement::desired(doc)?,
                k::SERVICE => super::service::desired(doc)?,
                k::IPPOOL => super::ippool::desired(doc)?,
                k::IP_ADDRESS => super::ipaddress::desired(doc)?,
                k::SNAPSHOT => super::snapshot::desired(doc)?,
                k::STORAGE_POOL => super::storage_pool::desired(doc)?,
                k::POD => super::pod::desired(doc)?,
                k::IMAGE => super::image::desired(doc)?,
                k::APP => super::app::desired(doc)?,
                k::VM => super::vm::desired(doc)?,
                k::FIREWALL_POLICY => super::firewall::desired(doc)?,
                k::NETWORK_ACCESS_RULE => super::network_access_rule::desired(doc)?,
                k::NETWORK_GATEWAY => super::network_gateway::desired(doc)?,
                k::NETWORK_ZONE => super::network_zone::desired(doc)?,
                k::SYSTEM_CONTAINER => super::system_container::desired(doc)?,
                k::HTTP_ROUTE | k::INGRESS => super::httproute::desired(doc)?,
                k::GATEWAY => super::tunnel::desired(doc)?,
                k::NODE => super::node::desired(doc)?,
                k::GITOPS_SOURCE => super::gitops::desired(doc)?,
                _ => reconcile::Desired {
                    kind: kind.to_string(),
                    name: doc.metadata.name.clone(),
                    fields: Default::default(),
                    converges: false,
                    ownable: true,
                },
            };
            // Keyed by the SAME (kind, name) the reconciler uses — `d` carries the
            // Kind's own plan name, so the lookup cannot drift from the resource.
            let fields: std::collections::BTreeSet<String> = doc
                .metadata
                .annotations
                .get(reconcile::IGNORE_FIELDS)
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|f| !f.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if !fields.is_empty() {
                ignore.insert((d.kind.clone(), d.name.clone()), fields);
            }
            out.push(d);
        }
    }
    Ok((out, ignore))
}

/// Everything on the machine, in the same form.
///
/// The converging Kinds are enumerated in full (that is what makes pruning
/// possible). The others are only probed for the names the manifest declares —
/// there is no way to enumerate, say, every HTTPRoute with an owner, so they can
/// never be prune candidates, and pretending otherwise would risk deleting
/// something nobody claimed.
pub(crate) fn actual_of(docs: &[manifest::ManifestDoc]) -> Result<Vec<reconcile::Actual>> {
    let mut out = super::policy::actual(docs)?;
    out.extend(super::container::actual()?);
    out.extend(super::volume::actual()?);
    out.extend(super::objectstorage::actual()?);
    out.extend(super::network::actual()?);
    out.extend(super::netroute::actual()?);
    out.extend(super::secret::actual()?);
    out.extend(super::config_kind::actual()?);
    out.extend(super::pipeline::actual()?);
    out.extend(super::compute_placement::actual()?);
    out.extend(super::service::actual()?);
    out.extend(super::ippool::actual()?);
    out.extend(super::ipaddress::actual()?);
    out.extend(super::node::actual()?);
    out.extend(super::snapshot::actual()?);
    out.extend(super::storage_pool::actual()?);
    out.extend(super::pod::actual()?);
    out.extend(super::image::actual(docs)?);
    out.extend(super::app::actual(docs)?);
    out.extend(super::vm::actual()?);
    out.extend(super::firewall::actual(docs)?);
    out.extend(super::network_access_rule::actual(docs)?);
    out.extend(super::network_gateway::actual()?);
    out.extend(super::network_zone::actual()?);
    out.extend(system_containers(docs)?);
    out.extend(super::httproute::actual(docs)?);
    out.extend(super::tunnel::actual(docs)?);
    out.extend(super::gitops::actual()?);
    let (_, cstore) = super::util::open_stores()?;
    let containers = cstore.list()?;
    for kind in super::kinds::stack_kinds() {
        if super::kinds::converges(kind) {
            continue;
        }
        for doc in manifest::of_kind(docs, kind) {
            let (present, _) = presence(kind, doc, &containers);
            if present == "yes" {
                out.push(reconcile::Actual {
                    kind: kind.to_string(),
                    name: doc.metadata.name.clone(),
                    fields: Default::default(),
                    owner: None,
                    last_applied: None,
                    protect: false,
                });
            }
        }
    }
    Ok(out)
}

/// [`actual_of`], with what the node API used to stamp for every project handed
/// to `owner` where `docs` name it (ADR-0106 D7). Only the node API asks.
fn actual_for(
    docs: &[manifest::ManifestDoc],
    owner: Option<&str>,
) -> Result<Vec<reconcile::Actual>> {
    let mut actual = actual_of(docs)?;
    if std::env::var_os(reconcile::TAKE_OVER_ENV).is_some() {
        reconcile::take_over(&mut actual, owner, |kind, name| {
            docs.iter()
                .any(|d| d.kind == kind && manifest::plan_name(d) == name)
        });
    }
    Ok(actual)
}

/// The registered SystemContainers, for [`actual_of`].
///
/// Read back from the provider, as every converging Kind is. When the provider
/// cannot be reached AND the manifest declares no SystemContainer, the records
/// alone stand in: nothing in this plan diffs their fields, and a prune reads
/// only what a record carries — a prune that must then delete one still needs
/// the provider, and fails there, naming it.
///
/// Without this, one leftover record of a provider that is no longer
/// configured (a node taken down, its env gone) made EVERY `stack apply` fail
/// — a manifest with only a Gateway in it included — with «no system-container
/// provider is configured», for a container nobody asked about. Measured
/// 2026-12-07.
///
/// `delonix drift` compares fields, so it must not read the records as an
/// observation: it reports the Kind as not checked instead (see
/// `drift::cmd_drift`).
fn system_containers(docs: &[manifest::ManifestDoc]) -> Result<Vec<reconcile::Actual>> {
    match super::system_container::actual() {
        Ok(actual) => Ok(actual),
        Err(_) if declares_no_system_container(docs) => super::system_container::recorded(),
        Err(e) => Err(e),
    }
}

/// Pure: the manifest has no `SystemContainer` document.
fn declares_no_system_container(docs: &[manifest::ManifestDoc]) -> bool {
    manifest::of_kind(docs, super::kinds::SYSTEM_CONTAINER).is_empty()
}

/// The lines an `Update` prints: the fields that change live, and — on a
/// stopped VM — the ones written for its next boot, which are not live and
/// must not be said to be. Pure.
fn update_lines(c: &Change) -> Vec<String> {
    let cold = c.diffs.iter().filter(|d| d.reboot).count();
    let live = c.diffs.len() - cold;
    let mut out = Vec::new();
    if live > 0 {
        out.push(super::po::tf(
            "{kind}/{name}: updating {n} field(s) live",
            &[
                ("kind", &c.kind),
                ("name", &c.name),
                ("n", &live.to_string()),
            ],
        ));
    }
    if cold > 0 {
        out.push(super::po::tf(
            "{kind}/{name}: {n} field(s) written for its next boot (it is stopped)",
            &[
                ("kind", &c.kind),
                ("name", &c.name),
                ("n", &cold.to_string()),
            ],
        ));
    }
    out
}

/// What the plan knows about each resource that is not a field (see
/// [`reconcile::Facts`]): today only the VMs have any — their power state,
/// the fields their backend redefines across a reboot, and their hotplug
/// ceilings. A manifest without a VM opens no VM store.
fn facts_of(
    docs: &[manifest::ManifestDoc],
) -> Result<std::collections::BTreeMap<(String, String), reconcile::Facts>> {
    if !docs.iter().any(|d| d.kind == k::VM) {
        return Ok(Default::default());
    }
    super::vm::facts()
}

/// Applies, BEFORE the creation layers, every VM change whose fields converge
/// across a reboot (ADR-0012): a `Reboot` (running VM) or an `Update` on a
/// stopped one. Called after `refuse_unallowed`, so a reboot nobody
/// authorised never reaches here.
fn reboot_for_converge(changes: &[Change]) -> Result<()> {
    for c in changes {
        if c.kind != k::VM || !matches!(c.action, Action::Reboot | Action::Update) {
            continue;
        }
        if !c.diffs.iter().any(|d| d.reboot) {
            continue;
        }
        super::vm::converge_across_reboot(&c.name, &c.diffs, c.action == Action::Reboot)?;
    }
    Ok(())
}

/// Reads both sides and decides. The decision itself is
/// [`reconcile::plan`] — pure, and tested as data.
pub(crate) fn build_plan(docs: &[manifest::ManifestDoc], stack: &str) -> Result<Vec<Change>> {
    let (desired, ignore) = desired_of(docs)?;
    let actual = actual_for(docs, None)?;
    let mut changes =
        reconcile::plan_with_facts(&desired, &actual, stack, &facts_of(docs)?, &ignore);
    // Attach the prerequisites the host does not meet — the difference between
    // «will exist» and «will work». They were already computed before this, but
    // only the END of an `apply` printed them: a user learned that their NFS
    // volume does not actually mount AFTER creating it, and only if the apply
    // got that far (it often does not — the mount is what fails).
    //
    // The host is probed ONCE for the whole plan: the probe shells out looking
    // for mount helpers and a hypervisor, and doing it per resource would make a
    // plan of twenty volumes twenty times slower for twenty identical answers.
    let env = super::conditions::Env::probe();
    // What each existing container/VM was CREATED with, read once for the whole
    // plan (see `conditions::CREATED_SPEC`). A store that cannot be read degrades
    // to «no record», which only makes the warning say «not verifiable» — the
    // conservative side; it never hides one.
    let created_containers = super::container::created_specs().unwrap_or_default();
    let created_vms = super::vm::created_specs().unwrap_or_default();
    let created_pods = super::pod::created_specs().unwrap_or_default();
    for c in changes.iter_mut() {
        // A deletion candidate is not in the manifest at all — there is no
        // document to derive prerequisites from, and it is on its way out.
        let Some(doc) = docs
            .iter()
            .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
        else {
            continue;
        };
        // Only the FAILING ones: a list of satisfied prerequisites is noise, and
        // noise in a plan is what makes people stop reading it.
        c.conditions = super::conditions::conditions_for(doc, &env)
            .into_iter()
            .filter(|x| !x.ok)
            .collect();
        // A VM the registry does not know but the provider does: planning a
        // `Create` would build a second VM of the same name beside the first.
        // The provider is asked only for what would otherwise be a `Create`.
        if c.kind == k::VM && c.action == reconcile::Action::Create {
            match super::vm::provider_holds(doc) {
                Ok(Some(true)) => {
                    c.action = reconcile::Action::Conflict;
                    c.changed = false;
                    c.reason = Some(format!(
                        "the provider already holds a VM named '{}' that this node's registry \
                         does not know — creating would make a second one. Remove it at the \
                         provider, or rename this VM",
                        c.name
                    ));
                }
                Ok(_) => {}
                Err(e) => eprintln!(
                    "{}",
                    super::po::tf(
                        "warning: could not ask the provider whether VM '{name}' exists: {err}",
                        &[("name", &c.name), ("err", &e.to_string())],
                    )
                ),
            }
        }
        // ADR-0117: a node that holds local data may not change or drop its declared
        // region/zone. Said HERE, about one resource, and not propagated out of
        // `node::desired` — `desired_of` uses `?` on all 28 Kinds, so a refusal there
        // answered `stack plan` with no plan at all, for every resource in the file.
        //
        // The same shape as the VM above: a refusal only discoverable by reading real
        // state (there the provider, here the volumes on this disk) becomes a per-resource
        // `Conflict` with a named reason, and `refusal` below then refuses the apply with
        // nothing changed. A `Conflict` authorises no flag, which is ADR-0117 D3 (no
        // override) expressed in machinery that already existed.
        if c.kind == k::NODE {
            if let Some(e) = super::node::topology_refusal(doc) {
                c.action = reconcile::Action::Conflict;
                c.changed = false;
                // English, like every `reason`: part of the `-o json` payload (ADR-0005).
                c.reason = Some(e.to_string());
            }
        }
        // The node's runtime ceiling may be raised or tightened by an apply and never
        // lowered (owner decision, 2026-12-08). The SAME shape as the two above: the
        // refusal needs the ceiling on disk to be seen at all, so it becomes a
        // per-resource `Conflict` carrying DX-7803 and this module's remedy, and the
        // `refusal`/`detailed_exit` machinery below then refuses the apply and answers a
        // drift gate with an error instead of «there are changes».
        //
        // Before this the plan said «1 field(s) to update» for a document `apply_one`
        // would refuse, and `--detailed-exitcode` answered 2 — a gate going green on a
        // plan no apply would ever carry out.
        if c.kind == k::RUNTIME_POLICY {
            if let Some(e) = super::policy::ceiling_refusal(doc) {
                c.action = reconcile::Action::Conflict;
                c.changed = false;
                // Collapsed to ONE line, unlike the Node refusal above: this
                // rule names every field that moved, so its error is several
                // lines by design — and a plan row is a row. The apply prints
                // the same error unflattened, where the newlines help.
                c.reason = Some(
                    e.to_string()
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
        }
        // ADR-0120 D3. The action stays a `Replace` — D1 decided `--replace Snapshot/<name>`
        // still authorises it — but the REASON stops describing the diff and starts naming
        // the loss: which artifact goes, and that a snapshot is not re-creatable. Attached
        // here, so `stack plan`, `stack diff` and the `-o json` payload all carry it, which
        // is the whole point: the operator reads the plan BEFORE authorising the apply.
        if c.kind == k::SNAPSHOT && c.action == reconcile::Action::Replace {
            if let Some(r) = super::snapshot::repoint_reason(doc) {
                c.reason = Some(r);
            }
        }
        // Before `recreated` below is read: this may turn a `NoOp` into a `Replace`.
        if c.kind == k::POD {
            super::pod::plan_uncompared(
                c,
                doc,
                created_pods.get(&c.name),
                ignore.get(&(c.kind.clone(), c.name.clone())),
            );
        }
        // A `kind: VirtualMachine` accepts 36 spec fields and the reconciler compares five.
        // On a Create that is harmless — creation applies the whole spec. On a
        // VM that ALREADY EXISTS it was a silent drop: the plan said "no
        // changes" for a manifest declaring a TPM, a CPU topology and two extra
        // disks the machine did not have, and the apply reported success.
        //
        // Naming the fields is deliberately NOT the same as converging them
        // (see the ADR on the reboot class): converging these means rebooting
        // the VM, which is a capability, whereas saying so is honesty. The
        // engine ships the honesty first.
        //
        // Nor on a `Replace`: the recreate applies the whole spec too, so after
        // it the warning would be false the moment it was printed.
        let recreated = matches!(
            c.action,
            reconcile::Action::Create | reconcile::Action::Replace
        );
        if c.kind == k::VM && !recreated {
            if let Some(cond) =
                super::vm::unconverged_fields_condition(doc, created_vms.get(&c.name))
            {
                c.conditions.push(cond);
            }
        }
        // Same thing, for the MOST USED Kind — and where the gap was widest: 43
        // spec fields against eleven compared. On a container already running,
        // changing `env`, `user`, `capAdd`, `readOnly` or `command` gave "no
        // changes" and `--detailed-exitcode` 0, i.e. a drift gate green in CI on
        // top of real drift. The reasoning was already written up above and
        // applied only to `Vm`; the Container was the one that needed it most.
        if c.kind == k::CONTAINER && !recreated {
            if let Some(cond) =
                super::container::unconverged_fields_condition(doc, created_containers.get(&c.name))
            {
                c.conditions.push(cond);
            }
        }
        // Same shape, same reason: on a Create the network is about to be built
        // by this very apply, so «it has no physical plane» is not a finding.
        // On anything else it is — and it was invisible, because `Realized` was
        // computed from the document and never from the machine.
        if c.kind == k::NETWORK && c.action != reconcile::Action::Create {
            if let Some(cond) = super::conditions::network_not_realized(doc, &env) {
                c.conditions.push(cond);
            }
        }
    }
    Ok(changes)
}

/// The answer that says nothing. A Kind is only allowed to carry it while it
/// CONVERGES — for one that does not, it is exactly the «nobody got to it»
/// reading that `not_converged_reason` exists to prevent, and there is a test
/// enforcing that.
pub(crate) const NOT_CONVERGED_GENERIC: &str = "not converged in this version";

/// Why a Kind is still ensure-present.
///
/// A generic «this Kind does not converge yet» reads as «nobody got to it», and
/// for most of these that is not true — each one has a concrete obstacle, and
/// naming it is the difference between a gap and a decision. Kept next to
/// `cmd::kinds` so flipping a Kind's `converges` without removing its excuse
/// here is visible in one screen.
///
/// Returns the ENGLISH literal, translated at the point of printing. Returning
/// `po::t(...)` here made the value depend on the active language, so the test
/// that compares it against `NOT_CONVERGED_GENERIC` silently stopped checking
/// anything under `--l18n=pt` — a gate that only guards one language is not a
/// gate.
fn not_converged_reason(kind: &str) -> &'static str {
    let _ = kind;
    NOT_CONVERGED_GENERIC
}

/// Which fields the plan compares, per converging Kind.
///
/// This exists because the honest answer to «why did my `env:` change not show
/// up in the plan?» is a list, and making the user read the source for it is the
/// opposite of the goal. The comparable set is deliberately conservative: a
/// field whose two sides normalize differently would show as a difference on
/// EVERY plan, and a plan that always reports drift is worth less than no plan.
fn print_compared_fields() {
    println!(
        "{}",
        super::po::t("Fields compared by `stack plan`, per Kind:")
    );
    println!();
    let mut t = super::output::Table::new(&["KIND", "DOMAIN", "FIELDS"]);
    for (kind, fields) in compared_fields_table() {
        t.row(vec![
            kind.to_string(),
            super::kinds::domain_label(kind).to_string(),
            fields.join(", "),
        ]);
    }
    t.print();
    println!();
    println!(
        "{}",
        super::po::t(
            "On a VirtualMachine (ADR-0012): `labels` and `credentials` converge in place; \
             `vcpus` and `memory` grow live up to `vcpusMax`/`memoryMax` on a backend that \
             hotplugs; any other change to those four (and `network` on Cloud Hypervisor) is a \
             reboot — stop and start, the disk kept, authorised by `--reboot`; `disk`, \
             `backend` (and `network` elsewhere) recreate the VM, authorised by `--replace`."
        )
    );
    println!();
    print_not_converged();
    println!();
    print_kind_catalogue();
}

/// Every Kind and what it IS — the table `cmd::kinds` holds, printed.
///
/// Under `--fields` because the questions arrive together: someone reading «what
/// does the plan compare?» is one line away from «which Kinds are there, and
/// which of these names is just another spelling of one I already use». The
/// FORM column is the one that cannot be guessed from the docs of each Kind: it
/// says whether a document survives the load or is rewritten into another Kind,
/// which is why a `kind: Egress` never shows up in a plan under that name.
fn print_kind_catalogue() {
    println!("{}", super::po::t("All Kinds, by area of action:"));
    println!();
    let mut t = super::output::Table::new(&[
        "KIND",
        "DOMAIN",
        "FORM",
        "STACK GROUP",
        "NAMESPACED",
        "PRESENCE",
    ]);
    for f in super::kinds::all() {
        t.row(vec![
            f.kind.to_string(),
            f.domain.label().to_string(),
            form_label(f.form),
            // `-` is never bare: the reason follows the table, for the same
            // reason the converge/teardown obstacles are spelt out — a Kind
            // that is silently absent reads as «nobody got round to it».
            if f.stack_group.is_empty() {
                "-".to_string()
            } else {
                f.stack_group.to_string()
            },
            super::po::t(namespaced_label(f.namespaced)).to_string(),
            super::po::t(presence_label(f.presence)).to_string(),
        ]);
    }
    t.print();
    for f in super::kinds::all() {
        if let Some(why) = super::kinds::stack_group_absent_reason(f.kind) {
            println!();
            println!(
                "{}",
                super::po::tf(
                    "{kind} cannot be a group of a Stack: {why}",
                    &[("kind", f.kind), ("why", super::po::t(why))]
                )
            );
        }
    }
}

/// `Deprecated`/`Sugar`/`Compat` all name their target, and the arrow is the
/// point: it is the answer to «why did my document come out as another Kind?».
fn form_label(form: super::kinds::Form) -> String {
    use super::kinds::Form;
    let word = super::po::t(match form {
        Form::Primary => "primary",
        Form::Aggregate => "aggregate",
        Form::Sugar(_) => "sugar",
        Form::Compat(_) => "compat",
        Form::Sunset(_) => "sunset",
    });
    // The target comes from `successor` and not from this `match`, so the two
    // cannot disagree about which forms have one. `successor` and not
    // `lowers_to`: a `Sunset` Kind names a replacement without lowering to it,
    // and printing no arrow for it would hide the only thing worth saying.
    match form.successor() {
        Some(to) => format!("{word} → {to}"),
        None => word.to_string(),
    }
}

/// `PerDocument` prints as what it is — a Kind where the answer is in the
/// document — which is more use than a `yes` that is only sometimes true.
fn namespaced_label(n: super::kinds::Namespaced) -> &'static str {
    use super::kinds::Namespaced;
    match n {
        Namespaced::Never => "-",
        Namespaced::Always => "yes",
        Namespaced::PerDocument => "per document",
    }
}

/// Returns the ENGLISH literal, translated at the point of printing — the same
/// rule `not_converged_reason` follows, and for the same reason: a value that
/// depends on the active language stops the tests from checking anything under
/// `--l18n=pt`.
fn presence_label(p: super::kinds::Presence) -> &'static str {
    use super::kinds::Presence;
    match p {
        Presence::Registry => "registry",
        Presence::Derived => "derived",
        Presence::Declarative => "declarative",
        Presence::NotObservable => "not observable",
    }
}

/// The compared fields, per Kind — ONE source for the printed table and for the
/// test that keeps it aligned with the `converges` column of `cmd::kinds`.
pub(crate) fn compared_fields_table() -> Vec<(&'static str, &'static [&'static str])> {
    vec![
        (
            k::RUNTIME_POLICY,
            super::policy::RECONCILED_RUNTIME_POLICY_FIELDS,
        ),
        (k::CONTAINER, super::container::RECONCILED_CONTAINER_FIELDS),
        (k::VOLUME, super::volume::RECONCILED_VOLUME_FIELDS),
        (
            k::OBJECT_STORAGE,
            super::objectstorage::RECONCILED_OBJECT_STORAGE_FIELDS,
        ),
        (k::NETWORK, super::network::RECONCILED_NETWORK_FIELDS),
        (k::NETWORK_ROUTE, super::netroute::RECONCILED_ROUTE_FIELDS),
        (k::SECRET, super::secret::RECONCILED_SECRET_FIELDS),
        (k::CONFIG, super::config_kind::RECONCILED_CONFIG_FIELDS),
        (k::PIPELINE, super::pipeline::RECONCILED_PIPELINE_FIELDS),
        (
            k::COMPUTE_PLACEMENT,
            super::compute_placement::RECONCILED_COMPUTE_PLACEMENT_FIELDS,
        ),
        (k::SERVICE, super::service::RECONCILED_SERVICE_FIELDS),
        (k::IPPOOL, super::ippool::RECONCILED_IPPOOL_FIELDS),
        (
            k::IP_ADDRESS,
            super::ipaddress::RECONCILED_IP_ADDRESS_FIELDS,
        ),
        (k::NODE, super::node::RECONCILED_NODE_FIELDS),
        (k::SNAPSHOT, super::snapshot::RECONCILED_SNAPSHOT_FIELDS),
        (
            k::STORAGE_POOL,
            super::storage_pool::RECONCILED_STORAGE_POOL_FIELDS,
        ),
        (k::IMAGE, super::image::RECONCILED_IMAGE_FIELDS),
        (k::APP, super::app::RECONCILED_APP_FIELDS),
        (k::VM, super::vm::RECONCILED_VM_FIELDS),
        (k::FIREWALL_POLICY, super::firewall::RECONCILED_FW_FIELDS),
        (
            k::NETWORK_ACCESS_RULE,
            super::network_access_rule::RECONCILED_NETWORK_ACCESS_RULE_FIELDS,
        ),
        (
            k::NETWORK_GATEWAY,
            super::network_gateway::RECONCILED_NETWORK_GATEWAY_FIELDS,
        ),
        (
            k::NETWORK_ZONE,
            super::network_zone::RECONCILED_NETWORK_ZONE_FIELDS,
        ),
        (
            k::SYSTEM_CONTAINER,
            super::system_container::RECONCILED_SYSTEM_CONTAINER_FIELDS,
        ),
        (k::HTTP_ROUTE, super::httproute::RECONCILED_HTTPROUTE_FIELDS),
        (k::INGRESS, super::httproute::RECONCILED_HTTPROUTE_FIELDS),
        (k::GATEWAY, super::tunnel::RECONCILED_TUNNEL_FIELDS),
        (
            k::GITOPS_SOURCE,
            super::gitops::RECONCILED_GITOPS_SOURCE_FIELDS,
        ),
        (k::POD, super::pod::RECONCILED_POD_FIELDS),
    ]
}

/// The reasons, printed under the table.
fn print_not_converged() {
    println!();
    println!(
        "{}",
        super::po::t(
            "The remaining Kinds are ensure-present — `apply` creates them if missing \
                      and never updates them. Each for a concrete reason, not for lack of \
                      attention:"
        )
    );
    let mut t = super::output::Table::new(&["KIND", "DOMAIN", "WHY IT DOES NOT CONVERGE"]);
    for kind in super::kinds::stack_kinds().filter(|k| !super::kinds::converges(k)) {
        t.row(vec![
            kind.to_string(),
            super::kinds::domain_label(kind).to_string(),
            super::po::t(not_converged_reason(kind)).to_string(),
        ]);
    }
    t.print();
    println!(
        "{}",
        super::po::t(
            "Not compared on a Container, and why: `env` and `command` (the record holds them \
             merged with the image's), `user` (the record stores the resolved uid), `labels` \
             (the engine adds its own)."
        )
    );
    println!(
        "{}",
        super::po::t(
            "On a Pod the rest of the spec (a member's `env`, `command`, `resources`, volumes, …) \
             is compared with the one it was created from, and a change is a replace."
        )
    );
}

fn plan_cmd(
    file: Option<PathBuf>,
    name: Option<String>,
    output: super::output::OutputFormat,
    detailed_exitcode: bool,
    prune: bool,
    fields: bool,
) -> Result<()> {
    if fields {
        print_compared_fields();
        return Ok(());
    }
    let output = super::config::resolve_output(&super::util::state_root(), output);
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load(&path)?;
    let stack = stack_name(&path, name.as_deref());
    super::gitops::refuse_self_target(&docs, &stack, super::gitops::Applier::Operator)?;
    // What the apply's gate refuses, the plan refuses: never «to create».
    refuse_invalid_graph(&docs)?;
    // The apply order is derived from the reference graph; a cyclic graph has no
    // valid order, so the plan refuses it up front naming the path — the same
    // refusal the apply makes, so the preview cannot disagree with the apply.
    refuse_reference_cycle(&docs)?;
    let changes = mark_unpruned(plan_with_digests(&docs, &stack)?, prune);
    match output {
        super::output::OutputFormat::Json => super::output::print_json(&changes)?,
        super::output::OutputFormat::Table => render_plan(&path, &stack, &changes),
    }
    // `terraform plan -detailed-exitcode`'s contract, which is what anyone
    // wiring this into CI already has in their fingers: 0 = nothing to do,
    // 2 = there are changes, 1 = the command failed. Opt-in, so the plain
    // `plan` keeps returning 0 and no existing script changes meaning.
    if detailed_exitcode {
        // The generic `DX-5601` says «belongs to another stack or only to the
        // provider». For a rule refusal that is false and names no way out — the
        // same upgrade `apply` already does on `refuse_unallowed`, which was
        // never done here, so a drift gate on a Node refusal (ADR-0117) read the
        // wrong code and the wrong sentence too. Both rules answer QUIET
        // variants: a plan must not write to the node's event log.
        let code = detailed_exit(&changes).map_err(|e| {
            super::node::topology_refusal_of(&docs)
                .or_else(|| super::policy::ceiling_refusal_of(&docs))
                .unwrap_or(e)
        })?;
        if let Some(code) = code {
            std::process::exit(code);
        }
    }
    Ok(())
}

/// A plan answers what `stack apply` WITH THE SAME FLAGS would do, and an
/// apply without `--prune` removes nothing. So without `prune` a `Delete` stays
/// in the plan — what this stack left behind must stay visible — but marked
/// kept: `changed: false`, which is what `--detailed-exitcode` and the JSON's
/// `changed` read. A drift gate used to answer 2 for ever after a resource left
/// the manifest, since the apply it pairs with never removes it. The action and
/// the `planDigest` are left as they are (the digest never reads `changed` nor
/// `reason`), so `apply --plan-digest` accepts either plan. Pure.
fn mark_unpruned(mut changes: Vec<Change>, prune: bool) -> Vec<Change> {
    if prune {
        return changes;
    }
    for c in changes.iter_mut().filter(|c| c.action == Action::Delete) {
        c.changed = false;
        // English, like every `reason`: it is part of the `-o json` payload.
        c.reason = Some(
            "no longer declared in the manifest — kept: `stack apply` removes it only with --prune"
                .to_string(),
        );
    }
    changes
}

/// What an apply records (ADR-0019): whether it asked the machine for anything,
/// and the counts of its revision. Both read the plan as THIS apply runs it —
/// `mark_unpruned` with its own `--prune` —, the same reading `stack plan
/// --detailed-exitcode` answers with. A `Delete` the apply keeps is counted as
/// `kept`, never as `delete`: a revision says what was asked for, and saying
/// it removed what it left would send whoever reads the history after an
/// incident looking for a removal that never happened. Pure.
fn revision_of(
    changes: &[Change],
    prune: bool,
) -> (bool, std::collections::BTreeMap<String, usize>) {
    let as_run = mark_unpruned(changes.to_vec(), prune);
    let asked = as_run.iter().any(|c| c.changed);
    let mut counts: std::collections::BTreeMap<String, usize> = reconcile::summary(&as_run)
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let kept = as_run
        .iter()
        .filter(|c| c.action == Action::Delete && !c.changed)
        .count();
    if kept > 0 {
        counts.remove("delete");
        counts.insert("kept".to_string(), kept);
    }
    (asked, counts)
}

/// The exit `--detailed-exitcode` answers for a plan, `None` being 0. A plan
/// with a `Conflict` is the error the apply would refuse it with (DX-5601,
/// exit 5), and it outranks «there are changes»: a conflict is not a change
/// (`changed` is false on it), so it used to read 0 — a drift gate saw a clean
/// plan that `stack apply` then refused. Pure.
fn detailed_exit(changes: &[Change]) -> Result<Option<i32>> {
    let conflicts = changes
        .iter()
        .filter(|c| c.action == Action::Conflict)
        .count();
    if conflicts > 0 {
        return Err(conflict_error(super::po::tf(
            "stack plan: {n} resource(s) belong to another stack or only to the provider — \
             `stack apply` would refuse this plan",
            &[("n", &conflicts.to_string())],
        )));
    }
    // A field the reconciler does not compare, CHANGED since the resource was
    // created, is drift too: the plan lists it as `=` with a `Converged=False`
    // condition, and this used to answer 0 over it — a CI drift gate stayed
    // green while the running container kept its old env (2026-12-02
    // production review). The unverifiable sibling (no record) is not counted.
    let drifted = changes.iter().any(|c| {
        c.changed
            || c.conditions
                .iter()
                .any(|x| x.reason == super::conditions::FIELDS_CHANGED)
    });
    Ok(drifted.then_some(2))
}

/// `DX-5601`: a resource the manifest declares is held by someone else. The
/// one constructor the apply's refusal and the plan's exit share, so the two
/// cannot drift to different numbers.
fn conflict_error(message: String) -> delonix_model::Error {
    delonix_model::Error::coded(5601, delonix_model::Error::Conflict(message))
}

/// The localized justification for a change, composed from the STRUCTURED
/// fields — never by translating `Change::reason`, which stays English because
/// it is part of the `-o json` payload (ADR-0005: machine-readable output does
/// not change with the locale).
fn explain(c: &Change) -> Option<String> {
    match c.action {
        // A `Replace` with no cold field is one the operator asked for by name
        // (`promote_named_replaces`): nothing differs, and saying «does not
        // converge live: » with an empty list would read as a bug.
        Action::Replace if c.cold_fields.is_empty() => {
            Some(super::po::t("recreate requested with `--replace`").to_string())
        }
        // A `Replace` whose cause was measured against real state carries its own
        // sentence (ADR-0120 D3: a Snapshot re-point). It is APPENDED to the field
        // list, not substituted for it: the field answers «why is this a replace»
        // and the reason answers «what do I lose», and an operator editing the
        // manifest to avoid the recreation needs the first as much as the second.
        Action::Replace if c.reason.is_some() => Some(format!(
            "{} — {}",
            super::po::tf(
                "does not converge live: {fields}",
                &[("fields", &c.cold_fields.join(", "))],
            ),
            c.reason.clone().unwrap_or_default(),
        )),
        Action::Replace => Some(super::po::tf(
            "does not converge live: {fields}",
            &[("fields", &c.cold_fields.join(", "))],
        )),
        Action::Reboot => Some(super::po::tf(
            "converges by a stop and a start, the disk kept: {fields}",
            &[("fields", &c.reboot_fields.join(", "))],
        )),
        // No owner: the conflict is a VM only the provider holds, and the
        // reason says so (English, as the JSON payload has it).
        Action::Conflict if c.owner.is_none() && c.reason.is_some() => c.reason.clone(),
        // The holder's stack is NOT named (ADR-0022): the reader has to choose
        // another name, and that does not need to know whose name it is. The
        // value is still in `-o json`'s `owner`, for the caller that owns both.
        Action::Conflict => {
            Some(super::po::t("the name is taken by another stack").to_string())
        }
        Action::Adopt => {
            Some(super::po::t("exists and belongs to no stack — will be taken over").to_string())
        }
        Action::Delete if !c.changed => Some(
            super::po::t("no longer declared in the manifest — kept, `--prune` removes it")
                .to_string(),
        ),
        Action::Delete => Some(super::po::t("no longer declared in the manifest").to_string()),
        // A Secret (and its cleartext sibling Config) converges per document, so
        // reaching here means THIS one reads its values from the environment or a
        // file, which a plan does not.
        Action::NotConverged if c.kind == k::SECRET || c.kind == k::CONFIG => Some(
            super::po::t(
                "its values come from fromEnv/fromEnvFile, which a plan does not read — ensured at apply",
            )
            .to_string(),
        ),
        Action::NotConverged => {
            Some(super::po::t("this Kind is ensure-present in this version").to_string())
        }
        _ => None,
    }
}

/// The human rendering of a plan.
fn render_plan(path: &Path, stack: &str, changes: &[Change]) {
    println!(
        "{}",
        super::po::tf(
            "Plan for stack \"{stack}\"  (manifest: {path})",
            &[("stack", stack), ("path", &path.display().to_string())],
        )
    );
    println!();
    if changes.is_empty() {
        println!("  {}", super::po::t("the manifest declares nothing"));
        return;
    }
    for c in changes {
        let head = format!("  {:<3} {}/{}", c.action.marker(), c.kind, c.name);
        match explain(c) {
            Some(r) => println!("{head}  — {r}"),
            None => println!("{head}"),
        }
        // A prerequisite the host does not meet is printed right under the
        // resource, because that is where it changes the decision: `+ Volume/x`
        // alone reads as "this will work", and this is the line that says it
        // will exist WITHOUT working.
        for cond in &c.conditions {
            println!(
                "        {} {}: {}",
                super::po::t("prerequisite"),
                cond.kind,
                cond.message
            );
        }
        for d in &c.diffs {
            // `∅` for absent on either side: an empty string and «the field is
            // not there» are different facts, and a diff that renders them the
            // same sends the reader looking for a change that is not there.
            let from = d.from.as_deref().unwrap_or("∅");
            let to = d.to.as_deref().unwrap_or("∅");
            if d.reboot {
                println!(
                    "        {}: {from} → {to}  ({})",
                    d.field,
                    super::po::t("reboot")
                );
            } else {
                println!("        {}: {from} → {to}", d.field);
            }
        }
    }
    println!();
    let s = reconcile::summary(changes);
    // A `Delete` the plan was not asked to prune is one the apply keeps
    // (`mark_unpruned`): «to remove» would promise what will not happen.
    let kept = changes
        .iter()
        .any(|c| c.action == Action::Delete && !c.changed);
    // The counter labels are translated for the human table; the JSON keeps the
    // stable `snake_case` keys (ADR-0005 — field names never change with the
    // locale, or every consumer in another language breaks).
    let parts: Vec<String> = s
        .iter()
        .map(|(k, n)| {
            let label = match *k {
                "create" => super::po::t("to create"),
                "adopt" => super::po::t("to adopt"),
                "update" => super::po::t("to update"),
                "replace" => super::po::t("to replace"),
                "reboot" => super::po::t("to reboot"),
                "unchanged" => super::po::t("unchanged"),
                "delete" if kept => super::po::t("kept, no longer declared (`--prune` removes)"),
                "delete" => super::po::t("to remove"),
                "conflict" => super::po::t("in conflict"),
                _ => super::po::t("not converging"),
            };
            format!("{n} {label}")
        })
        .collect();
    println!("{}: {}", super::po::t("Summary"), parts.join(" · "));
    if changes.iter().any(|c| c.action == Action::Replace) {
        println!();
        println!(
            "{}",
            super::po::t(
                "a replace destroys and recreates the resource — `stack apply` refuses it \
                 unless you pass `--replace`"
            )
        );
    }
    if changes.iter().any(|c| c.action == Action::Reboot) {
        println!();
        println!(
            "{}",
            super::po::t(
                "a reboot stops and starts the resource and keeps its disk — `stack apply` \
                 refuses it unless you pass `--reboot`"
            )
        );
    }
    if changes.iter().any(|c| c.action == Action::NotConverged) {
        println!(
            "{}",
            super::po::t(
                "`!` = this Kind is ensure-present in this version: `apply` creates it if \
                 missing and never updates it"
            )
        );
    }
}

/// `stack wait` — block until the stack is actually up.
///
/// **Why this is a command and not a `status` field on the manifest.** The
/// review that started this work asked for `status` separated from `spec`, and
/// the honest place for it turned out not to be the schema: a manifest
/// describes what the user WRITES, and nobody writes status. This engine also
/// persists no status — `reconcile_status`, `vm status` and `pod_ip` all derive
/// it on read, so a stored field would be a copy that goes stale. What was
/// genuinely missing is the CONSUMER: `apply` returns as soon as it has created
/// things, which is not the same as the stack working, and every CI pipeline
/// then invents its own `sleep`.
///
/// A failing PREREQUISITE (`conditions`) is reported but never waited on: a
/// volume that cannot mount in rootless will not start mounting in ninety
/// seconds, and blocking on it would turn an honest warning into a hang.
fn wait(file: Option<PathBuf>, timeout: u64) -> Result<()> {
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load(&path)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
    let env = super::conditions::Env::probe();

    // Said ONCE, up front: these never become true by waiting.
    for doc in &docs {
        for c in super::conditions::conditions_for(doc, &env)
            .into_iter()
            .filter(|c| !c.ok)
        {
            super::output::warn(&super::po::tf(
                "{kind}/{name}: {message}",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("message", &c.message),
                ],
            ));
        }
    }

    loop {
        let (_, cstore) = super::util::open_stores()?;
        let containers = cstore.list().unwrap_or_default();
        let mut pending: Vec<String> = Vec::new();
        for kind in super::kinds::stack_kinds() {
            for doc in manifest::of_kind(&docs, kind) {
                let (present, status) = presence(kind, doc, &containers);
                // `wait` blocks on exactly one condition — `Ready` — in every
                // Kind (ADR-0088 A2). `is_ready` is the uniform inverse of the
                // internal `is_pending`, so this is identical to what it did.
                if !is_ready(&present, kind, &status) {
                    pending.push(format!(
                        "{kind}/{} ({})",
                        doc.metadata.name,
                        // `absent` only for what is genuinely absent: `?` is a
                        // store that could not be read, and telling that one
                        // "absent" sends the reader looking for the wrong thing.
                        match present.as_str() {
                            "yes" => status.as_str(),
                            "no" => "absent",
                            _ => "unknown",
                        }
                    ));
                }
            }
        }
        if pending.is_empty() {
            println!(
                "{}",
                super::po::tf(
                    "stack \"{stack}\" is up",
                    &[("stack", &stack_name(&path, None))],
                )
            );
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            for p in &pending {
                eprintln!("  ✗ {p}");
            }
            // Not `Invalid`: nothing about the arguments is wrong, and the
            // resources may well be coming up right now. A reconciler waits
            // longer; it must not read this as «it broke».
            return Err(delonix_model::Error::Timeout(super::po::tf(
                "{n} resource(s) still not ready after {secs}s",
                &[
                    ("secs", &timeout.to_string()),
                    ("n", &pending.len().to_string()),
                ],
            )));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Whether `wait` still has to wait for this resource.
///
/// **A presence marker of `-` is not "absent".** This used to be
/// `present == "yes" && ready_status(...)`, which lumped together two states
/// that mean opposite things: a resource that is MISSING, and one that has no
/// observable presence to begin with. The declarative Kinds
/// (`Ingress`/`FirewallPolicy`/`HTTPRoute`/`Dependency`) are firewall directives
/// applied to a target, with no store of their own — `presence` reports `-` for
/// them and never `yes`. So ANY manifest containing one of them burned the whole
/// `--timeout` and then failed, over a stack that was entirely up: the command
/// written to replace CI's `sleep` was precisely the one CI could not use.
///
/// `ready_status` next door already had the right intent in its doc-comment
/// («Only the Kinds that HAVE a runtime state are judged on it»); what was
/// missing was the decision upstream of it.
///
/// **`?` stays pending, and that is deliberate**: it is what a store that could
/// not be read reports (`VolumeStore::open` failing), not just the unsupported
/// -kind arm. Calling an unknown "ready" would be the same dishonesty in the
/// other direction — which is why a Kind missing its `presence` arm is fixed
/// THERE and not by relaxing this.
fn is_pending(present: &str, kind: &str, status: &str) -> bool {
    match present {
        // Declarative: nothing to observe, so nothing to wait for.
        "-" => false,
        "yes" => !ready_status(kind, status),
        // "no" (absent) and "?" (unknown/unreadable) both keep waiting.
        _ => true,
    }
}

/// A container's status as `stack wait` and `stack ls` read it: its run state,
/// except that a running container with a MONITORED health check reports its
/// health instead (`starting`, `healthy`, `unhealthy`), so «ready» waits for
/// the check and not for the fork.
///
/// It used to be the run state alone, so `ready_status` — which accepts
/// `healthy` and says `unhealthy` and `starting` are NOT ready — never saw
/// either word: a container whose check had not passed yet, or had failed,
/// was `running`, and `stack wait` returned on it.
fn container_status(c: &delonix_compute::Container) -> String {
    let mut c = c.clone();
    delonix_linux::reconcile_status(&mut c);
    reported_status(&c)
}

/// [`container_status`] once the run state has been reconciled with the
/// process table. PURE.
fn reported_status(c: &delonix_compute::Container) -> String {
    let monitored = c.health.is_some() && !c.no_healthcheck;
    if monitored && c.status == delonix_model::records::Status::Running {
        return c
            .health_state
            .as_ref()
            .map_or_else(|| "starting".to_string(), |h| h.health.to_string());
    }
    c.status.to_string()
}

/// A pod's status: `running (n/n)` once every member is ready, `not ready
/// (k/n)` until then — the count is what the reader needs to see which half is
/// missing.
///
/// It used to be `<n> container(s)`, which `ready_status` never accepts, so
/// `stack wait` on a manifest with a Pod waited for its whole timeout and then
/// reported the pod as pending whatever its members were doing.
fn pod_status(members: &[&delonix_compute::Container]) -> String {
    let statuses: Vec<String> = members.iter().map(|c| container_status(c)).collect();
    pod_status_of(&statuses)
}

/// [`pod_status`] over its members' reported statuses. PURE.
fn pod_status_of(statuses: &[String]) -> String {
    let n = statuses.len();
    let ready = statuses
        .iter()
        .filter(|s| ready_status(k::CONTAINER, s))
        .count();
    if ready == n {
        format!("running ({ready}/{n})")
    } else {
        format!("not ready ({ready}/{n})")
    }
}

/// Whether a resource is READY — the one condition that means the same thing in
/// every Kind (ADR-0088 A2). It is the inverse of [`is_pending`]: the four-mode
/// presence marker and the per-Kind runtime `status` are its INTERNAL
/// computation, not a user-facing knob, and `stack wait` waits on exactly this.
/// DERIVED on read, never stored — the engine persists no status (see [`wait`]),
/// so `Ready` is computed from what the machine reports, not from a stale field.
pub(crate) fn is_ready(present: &str, kind: &str, status: &str) -> bool {
    !is_pending(present, kind, status)
}

/// Whether a resource's reported status counts as ready.
///
/// Only the Kinds that HAVE a runtime state are judged on it. A volume or a
/// network is ready by existing — inventing a readiness notion for them would
/// make `wait` block on something that will never change.
fn ready_status(kind: &str, status: &str) -> bool {
    match kind {
        // `unhealthy` is deliberately NOT ready, and `starting` is not either:
        // a container with a healthcheck is exactly the case this command
        // exists for, and treating "starting" as done would return the moment
        // the process forks — which is the `sleep 5` this replaces.
        k::CONTAINER | k::POD => {
            status.starts_with("Running") || status.starts_with("running") || status == "healthy"
        }
        k::VM => status.starts_with("Running") || status.starts_with("running"),
        _ => true,
    }
}

fn ls(file: Option<PathBuf>) -> Result<()> {
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load(&path)?;
    let (_, cstore) = super::util::open_stores()?;
    let containers = cstore.list().unwrap_or_default();
    // DOMAIN says WHAT AREA the Kind acts on (compute/storage/net-*/...), which
    // is the column that makes a mixed manifest readable: a `NetworkRoute` and a
    // `FirewallPolicy` sit next to each other and answer different questions.
    // NAMESPACE joins them for the same reason DOMAIN did: a manifest can
    // declare resources in more than one, and until this column existed the two
    // sat side by side looking alike. It hides itself when every row would say
    // `default` (`output::namespace_cell`).
    //
    // **No `--namespace` filter here, and that is deliberate.** This lists what
    // a FILE declares, not what a node holds — hiding part of the file reads as
    // «that resource is not declared», which is the same dishonesty the plan
    // already refuses when it prints a Kind it cannot converge instead of
    // omitting it.
    // SVC: what a browser can open for a workload the file declares (ADR-0048). Read from
    // the node, like PRESENT — it says nothing about a workload that is not there yet.
    let svc_index = super::svc::SvcIndex::load();
    let vms = delonix_vm::list(&super::util::state_root()).unwrap_or_default();
    let mut t = super::output::Table::new(&[
        "KIND",
        "DOMAIN",
        "NAME",
        "PRESENT",
        "STATUS",
        "SVC",
        "NAMESPACE",
    ]);
    for kind in super::kinds::stack_kinds() {
        for doc in manifest::of_kind(&docs, kind) {
            let name = &doc.metadata.name;
            let (present, status) = presence(kind, doc, &containers);
            let ns = doc.metadata.namespace.as_deref().unwrap_or_default();
            let ip: Option<&str> = match kind {
                k::CONTAINER => containers
                    .iter()
                    .find(|c| {
                        manifest::scoped_plan_name(&c.namespace, &c.name)
                            == manifest::plan_name(doc)
                    })
                    .and_then(|c| c.ip.as_deref()),
                k::VM => vms
                    .iter()
                    .find(|v| super::vm::vm_ref(v) == manifest::plan_name(doc))
                    .and_then(|v| v.ip.as_deref()),
                _ => None,
            };
            let svc = match kind {
                k::CONTAINER | k::VM => super::svc::cell(&svc_index.rows(name, ns, ip)),
                _ => "-".to_string(),
            };
            t.row(vec![
                kind.to_string(),
                super::kinds::domain_label(kind).to_string(),
                name.clone(),
                present,
                status,
                svc,
                super::output::namespace_cell(
                    doc.metadata.namespace.as_deref().unwrap_or_default(),
                    false,
                ),
            ]);
        }
    }
    t.drop_uninformative().print();
    Ok(())
}

fn describe(file: Option<PathBuf>) -> Result<()> {
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load(&path)?;

    let mut d = super::output::Describe::new();
    d.field("Manifest", path.display().to_string());
    d.field("Documents", docs.len().to_string());
    d.print();

    // Kinds the manifest brings but the stack does not know how to apply: better
    // to say so than to ignore silently (the `apply` would also ignore them, without warning).
    let unknown: Vec<&str> = docs
        .iter()
        .map(|doc| doc.kind.as_str())
        .filter(|k| !super::kinds::in_stack(k))
        .collect();
    if !unknown.is_empty() {
        println!();
        println!(
            "{}",
            super::po::tf(
                "WARNING: kinds not supported by the stack (ignored by `apply`): {kinds}",
                &[("kinds", &unknown.join(", "))],
            )
        );
    }

    let (_, cstore) = super::util::open_stores()?;
    let containers = cstore.list().unwrap_or_default();

    for kind in super::kinds::stack_kinds() {
        let of = manifest::of_kind(&docs, kind);
        if of.is_empty() {
            continue;
        }
        println!();
        let mut t =
            super::output::Table::new(&["KIND", "DOMAIN", "NAME", "PRESENT", "STATUS", "LABELS"]);
        for doc in of {
            let name = &doc.metadata.name;
            let (present, status) = presence(kind, doc, &containers);
            t.row(vec![
                kind.to_string(),
                super::kinds::domain_label(kind).to_string(),
                name.clone(),
                present,
                status,
                fmt_labels(&doc.metadata),
            ]);
        }
        t.print();
    }

    // Same source as `plan` and `apply` — a describe that showed a different
    // set of conditions than the plan of the same manifest would be a third
    // answer to one question. `build_plan` is read-only (the reconciler is
    // pure; `actual_of` only reads the stores, which this command already did).
    match build_plan(&docs, &stack_name(&path, None)) {
        Ok(changes) => print_missing_conditions(&changes),
        // A describe is a read: if the plan cannot be built, say so and still
        // print everything above rather than failing the whole command.
        Err(e) => super::output::warn(&super::po::tf(
            "could not evaluate prerequisites: {err}",
            &[("err", &e.to_string())],
        )),
    }
    Ok(())
}

/// Prints the MISSING honesty conditions (privilege/host prerequisites that would
/// make a resource be created but not work as it appears to: network mount in
/// rootless, hard quota without root, network driver without a physical plane,
/// restart on a Cloud Hypervisor VM). Only the missing ones — it is the actionable
/// surface of "what is missing for this to really work". Shared by `describe`
/// AND by the end of `apply`: whoever runs `apply` (the real creation flow)
/// MUST see this right then, not only if they happen to run `describe` afterwards.
/// Reads the conditions off the PLAN, not off the documents.
///
/// It used to recompute them from the docs with a second `Env::probe()` in the
/// same run, which was already wasteful and became wrong the moment a condition
/// depended on anything the plan knows and a document alone does not. The VM
/// «declared but not applied» warning is exactly that: it only makes sense once
/// the resource exists, so it is attached in `build_plan` where the action is
/// known — and this function silently did not show it, meaning the warning
/// appeared in `stack plan` and vanished in `stack apply`, which is the command
/// most people actually run. One source, both commands.
fn print_missing_conditions(changes: &[Change]) {
    let mut header = false;
    for change in changes {
        for c in &change.conditions {
            if !header {
                eprintln!();
                eprintln!(
                    "{}",
                    super::po::t("Conditions (attention — missing prerequisites):")
                );
                header = true;
            }
            eprintln!(
                "  {} '{}': {}=False ({}) — {}",
                change.kind, change.name, c.kind, c.reason, c.message
            );
        }
    }
}

/// `key=value` of the `metadata` labels (plus a `+N anno` if there are annotations),
/// or `-` if there are none — the organizational column of `describe`.
fn fmt_labels(meta: &manifest::Metadata) -> String {
    let mut parts: Vec<String> = meta
        .labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if !meta.annotations.is_empty() {
        parts.push(format!("+{} anno", meta.annotations.len()));
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(",")
    }
}

/// `(present, state)` of a declared resource. **Not a reconciler**: it only
/// answers "is there something with this name?", never compares the declared spec
/// with the real one (drift-detection is an orchestrator's job, deliberately out of
/// scope for this runtime — see `cmd::manifest`).
/// Whether a declared resource is present on the machine.
///
/// Takes the DOCUMENT and not just the name: an `Image`'s identity is its ref
/// (`spec.pull`/`spec.build.tag`), not `metadata.name`, and resolving the name
/// reported every image as absent unless the document happened to be named after
/// the tag.
fn presence(
    kind: &str,
    doc: &manifest::ManifestDoc,
    containers: &[delonix_compute::Container],
) -> (String, String) {
    let root = super::util::state_root();
    let name = doc.metadata.name.as_str();
    match kind {
        // A node-wide singleton — the document's name never selects among
        // several, there is only ever `<root>/policy.json`.
        k::RUNTIME_POLICY => super::policy::presence_of(),
        k::CONTAINER => match containers
            .iter()
            .find(|c| manifest::scoped_plan_name(&c.namespace, &c.name) == manifest::plan_name(doc))
        {
            Some(c) => ("yes".into(), container_status(c)),
            None => ("no".into(), "-".into()),
        },
        // A Pod is present if it has member containers (label `delonix.io/pod`),
        // and ready once every one of them is.
        k::POD => {
            let members: Vec<&delonix_compute::Container> = containers
                .iter()
                .filter(|c| {
                    c.labels
                        .get(super::pod::POD_LABEL)
                        .map(|v| v == name)
                        .unwrap_or(false)
                })
                .collect();
            if members.is_empty() {
                ("no".into(), "-".into())
            } else {
                ("yes".into(), pod_status(&members))
            }
        }
        // Storage is a network volume — it lives in the same store as the volumes.
        // A volume with a `share:` block lives in ITS NAMESPACE's sub-tree, not
        // the global store — looking only at the latter reported every share as
        // absent, which `wait` reads as «not up yet» forever.
        k::VOLUME => {
            let store = match delonix_volume::VolumeStore::open(&root) {
                Ok(s) => s,
                Err(e) => return ("?".into(), e.to_string()),
            };
            if doc.spec.get("share").is_some() {
                let ns = doc.metadata.namespace.as_deref().unwrap_or("default");
                return match delonix_volume::VolumeStore::open_scoped(&root, ns) {
                    Ok(scoped) => yes_no(scoped.inspect(name).is_ok()),
                    Err(e) => ("?".into(), e.to_string()),
                };
            }
            match store.list() {
                Ok(vs) => yes_no(vs.iter().any(|v| v.name == name)),
                Err(e) => ("?".into(), e.to_string()),
            }
        }
        // An object store's presence is its node record — the S3 identity on
        // the gateway (cephRgw) or the validated reference (external).
        k::OBJECT_STORAGE => super::objectstorage::presence_of(doc),
        k::NETWORK => match delonix_sdn::NetworkStore::open(&root).and_then(|s| s.list()) {
            Ok(ns) => yes_no(ns.iter().any(|n| n.name == name)),
            Err(e) => ("?".into(), e.to_string()),
        },
        // An image's identity is its REF, never the document name.
        k::IMAGE => match delonix_oci::ImageStore::open(&root) {
            Ok(s) => yes_no(
                s.resolve(super::image::image_ref(doc).as_deref().unwrap_or(name))
                    .is_ok(),
            ),
            Err(e) => ("?".into(), delonix_model::Error::from(e).to_string()),
        },
        // An App's identity is its OUTPUT image's ref, same reasoning as Image.
        k::APP => match delonix_oci::ImageStore::open(&root) {
            Ok(s) => yes_no(
                s.resolve(super::app::image_ref(doc).as_deref().unwrap_or(name))
                    .is_ok(),
            ),
            Err(e) => ("?".into(), delonix_model::Error::from(e).to_string()),
        },
        k::SECRET => match delonix_state::SecretStore::open(&root) {
            Ok(s) => yes_no(s.list().iter().any(|sec| sec.name == name)),
            Err(e) => ("?".into(), delonix_model::Error::from(e).to_string()),
        },
        k::CONFIG => match delonix_state::ConfigStore::open(&root) {
            Ok(s) => yes_no(s.list().iter().any(|cfg| cfg.name == name)),
            Err(e) => ("?".into(), delonix_model::Error::from(e).to_string()),
        },
        // `status` (and not the raw record) so the state comes reconciled with the
        // backend — a VM that died externally shows as Stopped, not Running.
        k::VM => match delonix_vm::status(&root, &manifest::plan_name(doc)) {
            Ok(vm) if vm.is_suspended() => ("yes".into(), "suspended".into()),
            Ok(vm) => ("yes".into(), vm.status.to_string()),
            Err(_) => ("no".into(), "-".into()),
        },
        // Ingress/Egress have no store of their own — they are firewall directives
        // applied to a target container, not resources with state. The `apply`
        // always applies them (idempotent); here we only note the nature.
        //
        // `NetworkRoute` was briefly listed here too, for the same reason — and
        // it no longer belongs: it gained a record of its own (`infra::RouteDef`)
        // when it became convergent, so there IS something to read back. Leaving
        // it in this arm made the one below unreachable, which `clippy` caught
        // and the tests did not: a route would report `-` (ready, nothing to
        // observe) whether or not it existed.
        k::INGRESS
        | k::FIREWALL_POLICY
        | k::HTTP_ROUTE
        | k::DEPENDENCY
        | k::NETWORK_ACCESS_RULE => ("-".into(), super::po::t("declarative").into()),
        // Declared vs. live are different questions for a route, and the answer
        // names which. Before any of this it fell through to `?`/`unsupported
        // kind` — `stack ls` could not say anything about a path it had opened.
        k::NETWORK_ROUTE => super::netroute::presence_of(doc),
        k::SERVICE => super::service::presence_of(doc),
        k::IPPOOL => super::ippool::presence_of(doc),
        k::IP_ADDRESS => super::ipaddress::presence_of(doc),
        k::NODE => super::node::presence_of(doc),
        k::SNAPSHOT => super::snapshot::presence_of(doc),
        k::STORAGE_POOL => super::storage_pool::presence_of(doc),
        k::NETWORK_GATEWAY => super::network_gateway::presence_of(doc),
        k::NETWORK_ZONE => super::network_zone::presence_of(doc),
        k::SYSTEM_CONTAINER => super::system_container::presence_of(doc),
        // A share has a record of its own, keyed by (namespace, name) — the
        // namespace comes from the document, which is why `load_record` takes
        // both and why guessing it is not an option.
        // A tunnel's record says whether an agent was started; the public URL
        // is status and deliberately not part of "is it there".
        k::GATEWAY => super::tunnel::presence_of(name),
        k::GITOPS_SOURCE => super::gitops::presence_of(doc),
        k::PIPELINE => super::pipeline::presence_of(doc),
        k::COMPUTE_PLACEMENT => super::compute_placement::presence_of(doc),
        _ => ("?".into(), super::po::t("unsupported kind").into()),
    }
}

fn yes_no(b: bool) -> (String, String) {
    if b {
        ("yes".into(), "present".into())
    } else {
        ("no".into(), "-".into())
    }
}

/// Refuses, before touching anything, whatever this `apply` is not allowed to do.
///
/// Runs BEFORE the first creation on purpose. `apply` is fail-fast without
/// rollback, so a stack containing one resource that needs recreating must not
/// get half-applied and only then complain — the user would be left with a
/// partially converged stack and a refusal, which is the worst of both.
/// Whether one `--replace` token authorises this change.
///
/// The comparison used to be raw string equality against `"{kind}/{name}"`,
/// so only the EXACT canonical spelling of the Kind counted: `--replace
/// container/web` and `--replace po/web` were silently no-ops, and the apply
/// was refused telling the caller to pass a flag they believed they had passed.
/// Recoverable — the message prints the canonical key — but the caller typed an
/// authorisation and it did not take, which is the worst way for a destructive
/// gate to behave.
///
/// The Kind half now goes through the same registry every other verb uses
/// ([`super::resource`]), so the plural and the shortnames work too. A token
/// whose head is not a Kind at all keeps the historical BARE NAME meaning
/// (`--replace web`) rather than becoming an error: that form is documented and
/// in use.
///
/// What deliberately did NOT get looser: the NAME still has to match exactly.
/// Resolving names is how `--replace` would start authorising a resource the
/// caller never mentioned.
fn replace_matches(token: &str, c: &Change) -> bool {
    match token.split_once('/') {
        Some((kind_tok, name)) => {
            name == c.name
                && super::resource::resolve_kind(kind_tok)
                    .map(|f| f.kind == c.kind)
                    .unwrap_or(false)
        }
        None => token == c.name,
    }
}

/// An explicit `--replace <Kind>/<name>` recreates that resource even when the
/// plan has no diff for it.
///
/// The reconciler compares a subset of each Kind's spec. For the rest the plan
/// attaches `Converged=False (FieldsNotCompared)` and tells the operator to
/// recreate with `--replace Container/<name>` — and that flag used to do
/// nothing: it only authorised changes the plan ALREADY proposed as `Replace`,
/// and an uncompared field never makes one. Measured 2026-10-02: an `env:`
/// changed on a running container, `stack apply --replace Container/<name>`
/// returned 0, and `container inspect` still showed the old env. The only path
/// that worked was `container rm -f` and a second apply.
///
/// So the operator naming a resource IS the diff: it becomes a `Replace` here,
/// before [`refuse_unallowed`], and from then on it goes through exactly the
/// path every other recreate takes (`destroy_for_replace`, the creation layers,
/// the stamp) — no second recreate path to drift from the first.
///
/// What is deliberately NOT promoted:
/// - `--replace all` and a bare name. `all` authorises what the plan proposes;
///   making it recreate every resource of the stack would turn a permission
///   into a demolition. A bare name can match several Kinds at once (a
///   `Container/db` and a `Volume/db`), and a forced recreate of a volume
///   discards its data — only the `Kind/name` form says which one.
/// - `Create`, `Replace`, `Delete`, `Conflict`: already decided (the conflict
///   is still refused by `refuse_unallowed`, whatever was named).
///
/// What is refused instead of ignored, before anything is touched: a Kind the
/// plan cannot recreate (ensure-present, or no teardown). Ignoring it would be
/// this same defect again — a flag that reads as obeyed and changes nothing.
fn promote_named_replaces(mut changes: Vec<Change>, replace: &[String]) -> Result<Vec<Change>> {
    for c in changes.iter_mut() {
        let named = replace
            .iter()
            .any(|r| r.contains('/') && replace_matches(r, c));
        if !named {
            continue;
        }
        match c.action {
            // A Reboot named by `--replace` is the operator asking for MORE
            // than the plan proposes (the disk too): the explicit recreate wins.
            Action::NoOp | Action::Update | Action::Adopt | Action::Reboot => {}
            Action::NotConverged => {
                return Err(delonix_model::Error::Invalid(super::po::tf(
                    "--replace {kind}/{name}: this Kind is ensure-present in this version and \
                     cannot be recreated by `stack apply` (nothing was changed)",
                    &[("kind", &c.kind), ("name", &c.name)],
                )))
            }
            _ => continue,
        }
        if !super::kinds::has_teardown(&c.kind) {
            let why = no_teardown_reason(&c.kind)
                .map(|w| super::po::t(w).to_string())
                .unwrap_or_else(|| "removing this Kind declaratively is not implemented".into());
            return Err(delonix_model::Error::Invalid(format!(
                "--replace {}/{}: {why}",
                c.kind, c.name
            )));
        }
        c.action = Action::Replace;
        // `changed` is `action.is_change()` everywhere else, and a recreate the
        // operator asked for by name IS a change — a `NoOp` promoted here kept
        // `changed: false`, so `revision_of` (which reads `changed`) dropped the
        // revision of a destructive recreate.
        c.changed = c.action.is_change();
        c.reboot_fields.clear();
        // English, like every `reason`: it is part of the `-o json` payload.
        c.reason = Some("recreate requested by --replace".to_string());
        // The recreate applies the whole spec: «not applied to the existing
        // container» would be false by the end of this very apply, which is
        // when the conditions are printed.
        c.conditions.retain(|x| {
            x.reason != super::conditions::FIELDS_CHANGED && x.reason != "FieldsUnverifiable"
        });
    }
    Ok(changes)
}

fn refuse_unallowed(changes: &[Change], replace: &[String], reboot: &[String]) -> Result<()> {
    let blocked = blocked_changes(changes, replace, reboot);
    if blocked.is_empty() {
        return Ok(());
    }
    for b in &blocked {
        eprintln!("  ✗ {b}");
    }
    Err(refusal(changes, blocked.len()))
}

/// The error a refused apply answers with. A `Conflict` is not a decision the
/// operator forgot to pass — no flag authorises it —, so it exits with the
/// conflict class like every other «someone else holds it» refusal of the CLI,
/// and outranks a `--replace`/`--reboot` the same plan also lacks. Pure.
fn refusal(changes: &[Change], blocked: usize) -> delonix_model::Error {
    let conflicts = changes
        .iter()
        .filter(|c| c.action == Action::Conflict)
        .count();
    if conflicts > 0 {
        return conflict_error(super::po::tf(
            "stack apply refused: {n} resource(s) belong to another stack or only to the \
             provider (nothing was changed)",
            &[("n", &conflicts.to_string())],
        ));
    }
    delonix_model::Error::Invalid(super::po::tf(
        "stack apply refused: {n} resource(s) need an explicit decision (nothing was changed)",
        &[("n", &blocked.to_string())],
    ))
}

/// One line per change the flags do not authorise. Pure.
fn blocked_changes(changes: &[Change], replace: &[String], reboot: &[String]) -> Vec<String> {
    let allow_all = replace.iter().any(|r| r == "all");
    let reboot_all = reboot.iter().any(|r| r == "all");
    let mut blocked = Vec::new();
    for c in changes {
        match c.action {
            Action::Conflict => blocked.push(format!(
                "{}/{}: {}",
                c.kind,
                c.name,
                explain(c).unwrap_or_default()
            )),
            // ADR-0120 D2 and D4. `all` authorises a `Replace` whose teardown REBUILDS
            // the resource from its document, and nothing more: where bytes nobody can
            // rebuild go with it, the mistake and the legitimate act are
            // indistinguishable, because NEITHER names the resource — not the flag, and
            // not any line the operator had to read. `--replace Volume/data` is a
            // sentence about `Volume/data`; `--replace all` is a sentence about a
            // thirty-resource stack that happens to delete a disk on the way.
            //
            // Which Kinds those are is a COLUMN (`kinds::replace_loss`) and not a list
            // here, so a Kind added later cannot compile without answering. `Snapshot`
            // answers `WhenPlanned`: its compared fields are the three target ones
            // (`RECONCILED_SNAPSHOT_FIELDS`), so today every Snapshot `Replace` IS a
            // re-point — the `reason` still gates it, and a compared field added later
            // (`labels`) stays covered by `all` with no second decision.
            Action::Replace => {
                let key = format!("{}/{}", c.kind, c.name);
                // A Kind with no teardown cannot be recreated AT ALL, so no flag
                // authorises this one — it belongs with the `Conflict` above and
                // not with the decisions below. `destroy_one` is fail-closed and
                // refuses it anyway, but only from inside
                // `destroy_for_replace`, after it has printed «recreating»:
                // measured 2026-12-08, `--replace Bucket/loja` and
                // `--replace all` both printed that line and then failed with
                // the «remove it on purpose» sentence. Refusing here is what
                // `promote_named_replaces` already promises in writing —
                // «refused instead of ignored, before anything is touched» —
                // which its own `_ => continue` arm cannot do for a `Replace`
                // the PLAN proposed, only for one a flag promoted.
                if !super::kinds::has_teardown(&c.kind) {
                    blocked.push(format!(
                        "{key}: {}",
                        match no_teardown_reason(&c.kind) {
                            Some(why) => super::po::t(why).to_string(),
                            None =>
                                "removing this Kind declaratively is not implemented".to_string(),
                        }
                    ));
                    continue;
                }
                let lost = match super::kinds::replace_loss(&c.kind) {
                    super::kinds::ReplaceLoss::Rebuilt => None,
                    super::kinds::ReplaceLoss::Always(what) => Some(what),
                    super::kinds::ReplaceLoss::WhenPlanned(what) => {
                        c.reason.is_some().then_some(what)
                    }
                };
                let named = replace.iter().any(|r| replace_matches(r, c));
                if named || (allow_all && lost.is_none()) {
                    continue;
                }
                blocked.push(match lost {
                    Some(what) => super::po::tf(
                        "{key}: {reason} — pass `--replace {key}` to destroy it; \
                         `--replace all` does not authorise destroying {what}",
                        &[
                            ("key", &key),
                            ("reason", &explain(c).unwrap_or_default()),
                            ("what", super::po::t(what)),
                        ],
                    ),
                    None => super::po::tf(
                        "{key}: {reason} — pass `--replace {key}` (or `--replace all`) to \
                         destroy and recreate it",
                        &[("key", &key), ("reason", &explain(c).unwrap_or_default())],
                    ),
                });
            }
            // Downtime is authorised as explicitly as data loss (ADR-0012
            // question 1): `--reboot`, by name or `all`.
            Action::Reboot if !reboot_all => {
                let key = format!("{}/{}", c.kind, c.name);
                if !reboot.iter().any(|r| replace_matches(r, c)) {
                    blocked.push(super::po::tf(
                        "{key}: {reason} — pass `--reboot {key}` (or `--reboot all`) to stop and \
                         start it (its disk is kept)",
                        &[("key", &key), ("reason", &explain(c).unwrap_or_default())],
                    ));
                }
            }
            _ => {}
        }
    }
    blocked
}

/// What a replayed revision brings back WITHOUT its contents — the question
/// ADR-0143 D2 makes `rollback` answer by name instead of in general.
///
/// # Why this reads `replace_loss` instead of a column of its own
///
/// D2 asks for «a column for what a rollback can and cannot restore». Measured
/// against the table: that column is already there. [`ReplaceLoss::Rebuilt`] is
/// defined as «a recreate rebuilds the resource from its document», which is
/// precisely the rollback question — a replay is a recreate from a recorded
/// document — and the other two variants both name something a document cannot
/// carry. A second column would be a seventh list with nothing forcing it to
/// agree with the first, which is the arrangement `domain/kinds.rs` exists to
/// have removed (see its header, and `Desired.ownable`).
///
/// `WhenPlanned` counts here even though it does not count in
/// [`blocked_changes`], and the difference is not an oversight. There it gates a
/// `Replace`, and the plan's own `reason` says whether THIS change discards
/// anything. Here the action is a `Create`: nothing existed to discard, and the
/// document still cannot bring the contents back. A `Snapshot` recreated from a
/// manifest is a snapshot of TODAY under the old name, which is worse than
/// empty — it looks like the backup it is not.
///
/// A `Replace` is deliberately NOT listed. `--replace` already names it, with a
/// sentence about the same bytes (`blocked_changes`), and asking twice for one
/// act would teach the operator to pass both flags without reading either.
fn unrestorable(changes: &[Change]) -> Vec<(String, &'static str)> {
    changes
        .iter()
        .filter(|c| c.action == Action::Create)
        .filter_map(|c| {
            let what = match super::kinds::replace_loss(&c.kind) {
                super::kinds::ReplaceLoss::Rebuilt => return None,
                super::kinds::ReplaceLoss::Always(what)
                | super::kinds::ReplaceLoss::WhenPlanned(what) => what,
            };
            Some((format!("{}/{}", c.kind, c.name), what))
        })
        .collect()
}

/// `--accept-partial <KIND>/<NAME>`, resource by resource, with no `all`.
///
/// ADR-0120 D2 settled the grammar and the exception in one measurement: `all`
/// authorises what a document rebuilds, and nothing more, because where bytes
/// nobody can rebuild go with it «the mistake and the legitimate act are
/// indistinguishable, since NEITHER names the resource». Every entry here is in
/// that second class by construction — that is what put it in the list — so
/// there is no `all` to accept at all, and `--accept-partial all` is refused as
/// a resource that is not in the plan rather than silently waved through.
fn unaccepted<'a>(
    unrestorable: &'a [(String, &'static str)],
    changes: &[Change],
    accept: &[String],
) -> Vec<&'a (String, &'static str)> {
    unrestorable
        .iter()
        .filter(|(key, _)| {
            !changes
                .iter()
                .filter(|c| &format!("{}/{}", c.kind, c.name) == key)
                .any(|c| accept.iter().any(|a| replace_matches(a, c)))
        })
        .collect()
}

/// How many documents of each Kind the manifest carries — a layer with none is
/// announced as skipped instead of pretending to have done work.
fn count_of_kinds(docs: &[manifest::ManifestDoc]) -> std::collections::BTreeMap<String, usize> {
    let mut m = std::collections::BTreeMap::new();
    for d in docs {
        *m.entry(d.kind.clone()).or_insert(0) += 1;
    }
    m
}

fn apply(
    file: Option<PathBuf>,
    name: Option<String>,
    dry_run: bool,
    replace: Vec<String>,
    reboot: Vec<String>,
    do_prune: bool,
    plan_digests: Vec<String>,
) -> Result<()> {
    // `--replace` is the flag that AUTHORIZES a destructive recreate, so a value
    // it cannot possibly match is refused here rather than ignored. Accepting
    // `--replace junk` in silence gives the illusion of having authorised
    // something; the recreate is then refused downstream by `refuse_unallowed`,
    // and the error the user reads talks about the resource, never about the
    // typo they made. `all` and `<Kind>/<name>` are the two shapes that mean
    // anything — see `refuse_unallowed`, which also accepts a bare name and is
    // why one is allowed here too.
    for r in &replace {
        let shape_ok = r == "all"
            || (r.split('/').count() == 2 && r.split('/').all(|p| !p.is_empty()))
            || (!r.contains('/') && !r.is_empty());
        if !shape_ok {
            return Err(delonix_model::Error::Invalid(super::po::tf(
                "--replace '{value}': expected `<Kind>/<name>` (e.g. `Container/web`), \
                 a bare resource name, or `all`",
                &[("value", r)],
            )));
        }
    }
    // Same rule for the flag that authorises DOWNTIME: a value it cannot
    // possibly match is refused, never read as an authorisation.
    for r in &reboot {
        if !reboot_token_shape_ok(r) {
            return Err(delonix_model::Error::Invalid(super::po::tf(
                "--reboot '{value}': expected `<Kind>/<name>` (e.g. `VirtualMachine/db`), \
                 a bare resource name, or `all`",
                &[("value", r)],
            )));
        }
    }
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load(&path)?;
    let stack = stack_name(&path, name.as_deref());
    refuse_stale_plan(&docs, &stack, &plan_digests)?;
    // `--dry-run` used to stop at the render and answer 0 without reading the
    // machine, so a plan the apply refuses (another stack's resource, a
    // Replace nobody authorised) previewed as fine. It now decides exactly
    // what the apply decides before its first write, and exits as it would.
    if dry_run {
        print_rendered(&docs)?;
        decide(
            &docs,
            &stack,
            &replace,
            &reboot,
            super::gitops::Applier::Operator,
        )?;
        return Ok(());
    }
    apply_docs(
        &docs,
        &path,
        name.as_deref(),
        replace,
        reboot,
        do_prune,
        None,
        super::gitops::Applier::Operator,
        None,
    )
}

/// `manifest render`: the manifest with every default filled in, and nothing
/// else — no plan, nothing read from the machine or written to it.
pub(crate) fn render(file: Option<PathBuf>) -> Result<()> {
    let path = manifest::resolve_path(file)?;
    print_rendered(&manifest::load(&path)?)
}

fn print_rendered(docs: &[manifest::ManifestDoc]) -> Result<()> {
    print!("{}", manifest::render_with_defaults(docs)?);
    Ok(())
}

/// The shapes an authorisation token can take: `all`, `<Kind>/<name>`, or a
/// bare name. Pure.
fn reboot_token_shape_ok(r: &str) -> bool {
    r == "all"
        || (r.split('/').count() == 2 && r.split('/').all(|p| !p.is_empty()))
        || (!r.contains('/') && !r.is_empty())
}

/// The plan with a digest on every change: the provider-derived one for the
/// network documents, and for every other Kind a digest of the change itself —
/// kind, name, action and every differing field with BOTH of its values. The
/// machine's value being inside is what makes it go stale when the machine moves.
pub(crate) fn plan_with_digests(
    docs: &[manifest::ManifestDoc],
    stack: &str,
) -> Result<Vec<Change>> {
    let mut changes = build_plan(docs, stack)?;
    for c in &mut changes {
        let net = match docs
            .iter()
            .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
        {
            Some(doc) => network_plan_digest(doc)?,
            None => None,
        };
        c.plan_digest = Some(net.unwrap_or_else(|| change_digest(c)));
    }
    Ok(changes)
}

/// SHA-256 (hex) over the canonical text of one change. Pure.
fn change_digest(c: &Change) -> String {
    use sha2::{Digest, Sha256};
    let mut text = format!("v1\n{}\n{}\n{:?}\n", c.kind, c.name, c.action);
    let mut cold = c.cold_fields.clone();
    cold.sort();
    text.push_str(&cold.join(","));
    text.push('\n');
    if let Some(o) = &c.owner {
        text.push_str(o);
    }
    text.push('\n');
    let mut diffs: Vec<_> = c.diffs.iter().collect();
    diffs.sort_by(|a, b| a.field.cmp(&b.field));
    for d in diffs {
        text.push_str(&format!("{}={:?}->{:?};", d.field, d.from, d.to));
    }
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The digest of one document's plan, for the Kinds that have one (ADR-0059
/// D4): those whose plan is decided from a remote provider's state.
fn network_plan_digest(doc: &manifest::ManifestDoc) -> Result<Option<String>> {
    match doc.kind.as_str() {
        k::NETWORK_GATEWAY => super::network_gateway::plan_digest(doc),
        k::NETWORK_ZONE => super::network_zone::plan_digest(doc),
        _ => Ok(None),
    }
}

/// The `planDigest` of every change in a saved `stack plan -o json` file
/// (`stack apply --plan <file>`, ADR-0088 A5). These are exactly the values
/// `--plan-digest` takes, so applying a saved plan reuses the staleness gate and
/// adds no second notion of state. An empty result (a plan with nothing to
/// change) gates nothing, the same as passing no `--plan-digest` — consistent
/// with the existing flag. A file that is not a plan array is a clear error.
fn digests_from_plan_file(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        delonix_model::Error::Invalid(super::po::tf(
            "cannot read the plan file {path}: {err}",
            &[
                ("path", &path.display().to_string()),
                ("err", &e.to_string()),
            ],
        ))
    })?;
    let changes: Vec<serde_json::Value> = serde_json::from_str(&text).map_err(|e| {
        delonix_model::Error::Invalid(super::po::tf(
            "{path} is not a `stack plan -o json` document: {err}",
            &[
                ("path", &path.display().to_string()),
                ("err", &e.to_string()),
            ],
        ))
    })?;
    Ok(changes
        .iter()
        .filter_map(|c| {
            c.get("planDigest")
                .and_then(|d| d.as_str())
                .map(String::from)
        })
        .collect())
}

/// `--plan-digest`: every network document's digest, recomputed now, has to
/// be one of those given — the `If-Match` rule applied to a plan. Checked
/// before the first write; without the flag nothing is checked and `apply`
/// plans and applies in one invocation, as it always has.
pub(crate) fn refuse_stale_plan(
    docs: &[manifest::ManifestDoc],
    stack: &str,
    given: &[String],
) -> Result<()> {
    if given.is_empty() {
        return Ok(());
    }
    let mut checked = 0;
    for doc in docs {
        let id = format!("{}/{}", doc.kind, doc.metadata.name);
        let now = match doc.kind.as_str() {
            k::NETWORK_GATEWAY | k::NETWORK_ZONE => network_plan_digest(doc)?.ok_or_else(|| {
                delonix_model::Error::from(delonix_networking::Error::StalePlan(format!(
                    "{id}: no plan digest can be computed (no provider resolves for it), so \
                     the plan it was given cannot be confirmed — nothing was written"
                )))
            })?,
            _ => continue,
        };
        checked += 1;
        if !given.iter().any(|g| g == &now) {
            return Err(delonix_networking::Error::StalePlan(format!(
                "{id}: the plan is stale — its digest is now {now}, which is not among the \
                 --plan-digest given. The manifest, what the provider holds, the provider or \
                 its capabilities changed since the plan. Nothing was written; plan again"
            ))
            .into());
        }
    }
    // Every other Kind: the digest of its change, recomputed from the machine
    // as it is now. A change the plan did not have (a resource that appeared,
    // a field someone edited by hand) gives a digest nobody holds.
    for c in plan_with_digests(docs, stack)? {
        if matches!(c.kind.as_str(), k::NETWORK_GATEWAY | k::NETWORK_ZONE) {
            continue;
        }
        let Some(now) = c.plan_digest.as_deref() else {
            continue;
        };
        checked += 1;
        if !given.iter().any(|g| g == now) {
            return Err(delonix_networking::Error::StalePlan(format!(
                "{}/{}: the plan is stale — its digest is now {now}, which is not among the \
                 --plan-digest given. The manifest or the machine changed since the plan. \
                 Nothing was written; plan again",
                c.kind, c.name
            ))
            .into());
        }
    }
    if checked == 0 {
        return Err(delonix_model::Error::Invalid(
            super::po::t(
                "--plan-digest was given, and the manifest has nothing to check it against",
            )
            .into(),
        ));
    }
    Ok(())
}

/// Everything `stack apply` decides before its first write: the guards, the
/// graph check, the plan, the `--replace`/`--reboot` typos and the refusal of
/// what the flags do not authorise. Reads the machine, writes nothing — the
/// one path the apply and its `--dry-run` share, so the preview cannot answer
/// differently from the apply.
fn decide(
    docs: &[manifest::ManifestDoc],
    stack: &str,
    replace: &[String],
    reboot: &[String],
    by: super::gitops::Applier,
) -> Result<Vec<Change>> {
    // A bootstrap stack that is also the stack the source's passes apply
    // into would declare only the source, and plan everything the passes
    // applied for deletion. Refused before anything else is read.
    super::gitops::refuse_self_target(docs, stack, by)?;
    refuse_invalid_graph(docs)?;
    // The creation pass walks the layers in the order the reference graph derives
    // (`run_layers_inner`); a cyclic graph has no order, so refuse it here — before
    // the first write — naming the path, rather than letting `run_layers_inner`
    // fail halfway. Acyclic by construction today; the guard is for ADR-0088 A4.
    refuse_reference_cycle(docs)?;
    // Decide EVERYTHING before changing anything, and refuse up front what this
    // invocation is not allowed to do (a conflict, or a recreation nobody asked
    // for). Only then start creating.
    let changes = build_plan(docs, stack)?;
    // A `--replace` that names nothing in this manifest is a typo, and a typo in
    // the flag that authorises a DESTRUCTIVE recreate has to be loud. Without
    // this, `--replace Container/wev` reads as authorised, the recreate is then
    // refused downstream, and the error the user reads names the resource — never
    // the misspelling that caused it.
    if !replace.iter().any(|r| r == "all") {
        for r in replace {
            // The same predicate `refuse_unallowed` authorises with. This check
            // used to be raw equality against the canonical `Kind/name`, so
            // `--replace container/web` — which `replace_matches` accepts — was
            // refused here as a typo before it could authorise anything.
            let hits = changes.iter().any(|c| replace_matches(r, c));
            if !hits {
                return Err(delonix_model::Error::Invalid(super::po::tf(
                    "--replace '{value}': no resource with that name in this manifest \
                     (`stack plan` lists them)",
                    &[("value", r)],
                )));
            }
        }
    }
    // Same for `--reboot`: a value naming nothing here is a typo, loudly.
    if !reboot.iter().any(|r| r == "all") {
        for r in reboot {
            if !changes.iter().any(|c| replace_matches(r, c)) {
                return Err(delonix_model::Error::Invalid(super::po::tf(
                    "--reboot '{value}': no resource with that name in this manifest \
                     (`stack plan` lists them)",
                    &[("value", r)],
                )));
            }
        }
    }
    let changes = promote_named_replaces(changes, replace)?;
    // The blocked list prints first (that is what `refuse_unallowed` does), and then the
    // error it produced is UPGRADED when the cause is ADR-0117: `refusal` is pure and
    // answers with the generic conflict DX-5601, «belongs to another stack or only to the
    // provider» — true of an ownership conflict, false here, and it names no way out. The
    // rule's own error carries DX-5004 and the relocation sequence that makes the write
    // legal, and is re-measured at this instant rather than read back from the plan.
    //
    // Data gravity outranks a `--replace`/`--reboot` the same plan also lacks, the way a
    // `Conflict` already does: a refusal about the only copy of someone's bytes is not a
    // decision the operator forgot to pass.
    refuse_unallowed(&changes, replace, reboot).map_err(|e| {
        super::node::topology_refusal_of(docs)
            .or_else(|| super::policy::ceiling_refusal_recorded(docs))
            .unwrap_or(e)
    })?;
    Ok(changes)
}

/// The graph check `stack apply` makes before its first write, and `stack plan`
/// before it lists anything: the apply is fail-fast without rollback, so a
/// broken reference (an `Ingress` pointing to a container that nobody declares)
/// must stop everything BEFORE the first creation, not halfway with half the
/// stack already in the kernel. The plan used to skip it and list as «to
/// create» what the apply then refused (finding `semantics-plan-vs-apply`,
/// 2026-12-08); one function, so the two cannot answer differently.
fn refuse_invalid_graph(docs: &[manifest::ManifestDoc]) -> Result<()> {
    let (issues, advisories) = validate_graph_both(docs);
    // Printed BEFORE the refusal check, so an advisory is seen even on the run
    // that stops for another reason.
    for a in &advisories {
        eprintln!("  ⚠ {a}");
    }
    if issues.is_empty() {
        return Ok(());
    }
    for i in &issues {
        eprintln!("  ✗ {i}");
    }
    Err(delonix_model::Error::Invalid(super::po::tf(
        "stack apply aborted: {what} (fix the manifest or use `stack validate`)",
        &[(
            "what",
            &issues_summary(
                issues.len(),
                shape_issue_count(docs),
                spec_issue_count(docs),
                name_issue_count(docs),
                // Zero, and not `unreadable_spec_count`: this gate's `issues`
                // are reference problems, so an unreadable spec is not among
                // them — the apply refuses that further down, by the same
                // validators, with the error the validator itself wrote.
                // Counting it here would subtract it from `refs` and report a
                // reference problem that is not there.
                0,
            ),
        )],
    )))
}

/// The apply itself, on documents already in hand.
///
/// Split out of `apply` so `rollback` can replay a recorded revision through
/// EXACTLY this path instead of growing a second one. `base` still comes from
/// `path` — a replayed manifest may reference files (`fromEnvFile`, a build
/// context) relative to where the manifest lives, and the record does not move
/// them.
///
/// `stack_override` lets `rollback` name the stack it was asked about, so a
/// manifest that has since moved directories still lands on the right owner.
/// `rollback_of` is recorded on the new revision: a rollback IS an apply, and
/// the history should say which one it replayed.
///
/// `by` says who applies: only a pull source's own pass may apply a manifest
/// declaring a source whose passes land in this very stack (ADR-0021).
///
/// `provenance` is ADR-0137 D4 guard 3: a pass hands over the commit it
/// resolved and the attestation it computed, and both go on the revision. A
/// hand-run apply passes `None`, because there was no commit and no pass.
#[allow(clippy::too_many_arguments)] // each argument is one flag of `stack apply`, `rollback` or the pass
pub(crate) fn apply_docs(
    docs: &[manifest::ManifestDoc],
    path: &Path,
    stack_override: Option<&str>,
    replace: Vec<String>,
    reboot: Vec<String>,
    do_prune: bool,
    rollback_of: Option<u32>,
    by: super::gitops::Applier,
    provenance: Option<super::revision::Provenance<'_>>,
) -> Result<()> {
    let stack = stack_name(path, stack_override);
    // One apply of a stack at a time (ADR-0088 A5). Two concurrent applies of the
    // same stack would race the per-resource stores and lose updates the same way
    // the record `update` methods guard against; held (RAII) until this returns.
    let _apply_lock = delonix_state::PathLock::acquire(&super::revision::apply_lock_path(
        &super::util::state_root(),
        &stack,
    ))?;
    let changes = decide(docs, &stack, &replace, &reboot, by)?;
    // A resource that has to be recreated is destroyed FIRST, so the normal
    // creation pass below builds it fresh. Doing it in this order means there is
    // exactly one creation path (the one that has always existed), instead of a
    // second "recreate" path that would drift away from it.
    let rolling = destroy_for_replace(&changes, docs)?;
    // A change that converges across a reboot (ADR-0012) is applied BEFORE the
    // creation layers: the VM is stopped, its new shape is written where the
    // next boot reads it (the record, and a remote node's own config), and the
    // VM layer below starts it again with the manifest's shape — the same
    // creation path every VM already takes, never a second one.
    reboot_for_converge(&changes)?;

    // Secrets first: `Storage.passwordSecret` and `Container.secret` reference them.
    // `base` = the manifest folder, so `fromEnvFile` resolves next to it.
    let base = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    // One LAYER per Kind, in the order below, each announced before it runs and
    // ticked with the time it took — the shape a CI log has, because that is what
    // an apply is: a pipeline whose stages depend on the previous one.
    //
    // No spinner and no fold here, deliberately: each layer prints its own
    // per-resource lines (`container/web: created`), which are the record of what
    // happened. A spinner would fight them for the same row, and folding them
    // would hide the one thing worth keeping. The animation belongs where a step
    // is SILENT for seconds — see `Progress` in `vm image build`/`vm create`.
    let mut layers = super::output::Layers::new(count_of_kinds(docs));
    // Every layer is grouped so a failure has somewhere to be caught. `apply`
    // stays fail-fast without rollback — nothing below undoes anything — but
    // what the successful layers CREATED must not be left ownerless; see
    // `salvage_ownership`.
    // The rendered manifest, captured BEFORE the layers run: it is what this
    // apply is about to act on, and rendering it after a failure would be
    // rendering documents that may no longer parse the same way. Rendering can
    // itself fail on a manifest the engine still accepts, and a revision is a
    // record — it never gets to stop an apply (ADR-0019).
    let rendered = manifest::render_with_defaults(docs).ok();
    // Whether this apply asked the machine for anything. A revision is a record
    // of what was ASKED FOR (ADR-0019), and an apply whose plan is entirely
    // `NoOp` asked for nothing the previous revision does not already say.
    //
    // Recording those was destroying the history it exists to keep: retention is
    // 20, pruned by the writer, so twenty re-applies of an unchanged manifest
    // scroll the apply that DID change something off the end. Measured on a
    // scratch root before this fix — four applies of one manifest wrote four
    // revisions, with `plan --detailed-exitcode` answering 0 the whole time. A
    // GitOps target reconciling on a 60s timer (ADR-0021) would erase its own
    // useful history in twenty minutes.
    //
    // The predicate is the one `--detailed-exitcode` reads — `changed`, after
    // `mark_unpruned` with THIS apply's `--prune` — and not a second one written
    // here, so «a revision was written» and «the plan reported changes» cannot
    // drift apart. They did once: the plan stopped counting a `Delete` an apply
    // without `--prune` keeps, while this still counted it, and every such
    // apply wrote a revision saying `delete` for what it left in place.
    let (asked_for_something, counts) = revision_of(&changes, do_prune);
    let manifest_shown = path.display().to_string();

    if let Err(e) = run_layers(&mut layers, docs, base, &rolling) {
        salvage_ownership(docs, &stack, &changes);
        // Recorded as FAILED, not skipped. After an incident the interesting
        // question is what the machine was asked to do, not what it managed to
        // do — a failed apply that created half a stack is precisely the
        // revision someone needs to read.
        // A failure is recorded whatever the plan said — including a plan with
        // no changes at all, which can still die in a layer. After an incident
        // the question is what the machine was asked to do; «nothing, and it
        // broke anyway» is an answer worth keeping.
        if let Some(r) = &rendered {
            super::revision::record(
                &super::util::state_root(),
                &stack,
                r,
                super::revision::Outcome {
                    manifest_path: &manifest_shown,
                    ok: false,
                    error: Some(&e.to_string()),
                    summary: counts,
                    rollback_of,
                    provenance,
                },
            );
        }
        return Err(e);
    }
    layers.done();

    // Everything that exists is now created; converge what differs, and stamp
    // ownership + the applied spec on all of it. The stamp is what makes the
    // NEXT plan a three-way diff instead of a two-way one.
    converge_and_stamp(docs, &stack, &changes)?;

    // Pruning LAST, and only when asked. Removing before converging could pull a
    // network out from under a container this same apply is about to attach to
    // it — the resource is only really unused once everything else has settled.
    if do_prune {
        prune(&changes)?;
    }

    if let (true, Some(r)) = (asked_for_something, &rendered) {
        super::revision::record(
            &super::util::state_root(),
            &stack,
            r,
            super::revision::Outcome {
                manifest_path: &manifest_shown,
                ok: true,
                error: None,
                summary: counts,
                rollback_of,
                provenance,
            },
        );
    }

    // After creating everything, say what was created but will NOT work as it
    // appears without a host prerequisite (network mount in rootless, etc.) —
    // it is here, in the real creation flow, that the user needs to know it.
    print_missing_conditions(&changes);
    Ok(())
}

/// After a layer fails: stamp ownership on what THIS apply created, so a
/// half-finished apply does not leak resources that nothing can reach.
///
/// `apply` is fail-fast without rollback, and that stays — destroying halfway is
/// worse than stopping. The defect this closes is not the abort, it is what the
/// abort left behind: the stamp was only written at the END, by
/// `converge_and_stamp`, so a failure before that left everything the earlier
/// layers had created WITHOUT an owner.
///
/// Measured 2026-08-25 against `b465300`: a volume created by such an apply did
/// not show in `stack plan` at all — not even as `Adopt`, because the corrected
/// manifest no longer declares it — and `stack destroy` took its stamped
/// siblings and left it behind, silently. In an engine whose `destroy` promises
/// to «remove everything this stack owns», that is a manifest-driven resource
/// leak.
///
/// **Only what this run CREATED, and only the resources that are really there.**
/// Two exclusions, and each one prevents a bug worse than the one being fixed:
///
/// - **Not `Update`.** The stamp writes `last-applied`, which is this engine's
///   answer to «did WE set this field?» — `reconcile::diff_fields` consults it
///   in exactly one branch, the one where a field is gone from the manifest but
///   still on the machine, to decide whether reverting it would be the tool
///   fighting its own user. Recording a spec that was never applied makes the
///   engine claim authorship of a value it did not set, and the bill arrives
///   later: the day that field leaves the manifest, it reverts something that
///   belonged to a human's `container update`. A resource that already existed
///   was stamped by the apply that created it, so it is not leaking either way.
///
///   (The first version of this comment claimed the change would instead read
///   as «already applied» and be lost. That is wrong, and reading the diff said
///   so: for a field the manifest still declares, `diff_fields` compares desired
///   against the machine and never looks at `last-applied` at all. The two rows
///   that DO depend on it — a hand-set field surviving untouched, and a field we
///   set being reverted once it leaves the manifest — are already pinned by a
///   pair of tests in `reconcile::tests`, which is why this exclusion gets no
///   third test of its own: a duplicate of a rule already fixed elsewhere is one
///   more thing to drift.)
/// - **Not `Adopt`.** Those existed BEFORE this run; leaving them alone
///   preserves the prior state, and taking ownership without converging would
///   claim a resource this apply never finished configuring.
///
/// Presence is probed with `actual_of` — the same probe the plan itself uses —
/// rather than assuming a layer that ran got everything created: the layer may
/// itself have failed halfway.
fn salvage_ownership(docs: &[manifest::ManifestDoc], stack: &str, changes: &[Change]) {
    let created: std::collections::BTreeSet<(String, String)> = changes
        .iter()
        .filter(|c| c.action == Action::Create)
        .map(|c| (c.kind.clone(), c.name.clone()))
        .collect();
    if created.is_empty() {
        return;
    }
    // Probing can itself fail while the machine is in a half-applied state.
    // Losing the stamp is bad; turning a failed apply into a panic or a second,
    // more confusing error is worse — the user still has to read the error that
    // actually stopped the apply.
    let Ok(actual) = actual_of(docs) else { return };
    let present: std::collections::BTreeSet<(String, String)> = actual
        .iter()
        .map(|a| (a.kind.clone(), a.name.clone()))
        .filter(|k| created.contains(k))
        .collect();
    if present.is_empty() {
        return;
    }
    // Said out loud, not silently: the apply FAILED, and a line claiming work
    // was done has to explain that this is bookkeeping, not progress.
    eprintln!(
        "{}",
        super::po::tf(
            "apply stopped; recording stack ownership of the {n} resource(s) it had already \
             created, so `stack destroy`/`--prune` can still reach them",
            &[("n", &present.len().to_string())],
        )
    );
    // Everything in `present` was CREATED by this apply (`Action::Create`), so
    // it is also what gets the creation record.
    if let Err(e) = stamp_all(docs, stack, Some(&present), &present) {
        eprintln!(
            "{}",
            super::po::tf(
                "WARNING: could not record ownership after the failed apply ({err}) — the \
                 resources it created are on the machine and no stack claims them",
                &[("err", &e.to_string())],
            )
        );
    }
}

/// The creation pass, one LAYER per Kind, in dependency order.
///
/// Extracted from `cmd_apply` so the whole pass has a single failure point to
/// catch. Each layer is announced before it runs and ticked with the time it
/// took — the shape a CI log has, because that is what an apply is: a pipeline
/// whose stages depend on the previous one.
///
/// No spinner and no fold here, deliberately: each layer prints its own
/// per-resource lines (`container/web: created`), which are the record of what
/// happened. A spinner would fight them for the same row, and folding them would
/// hide the one thing worth keeping. The animation belongs where a step is
/// SILENT for seconds — see `Progress` in `vm image build`/`vm create`.
fn run_layers(
    layers: &mut super::output::Layers,
    docs: &[manifest::ManifestDoc],
    base: &std::path::Path,
    rolling: &[String],
) -> Result<()> {
    let result = run_layers_inner(layers, docs, base, rolling);
    if result.is_err() {
        // A container some policy governs is created CLOSED and only opened once
        // the policy layers succeed. Say so when they did not: the workloads are
        // not lost, they are waiting, and re-running the apply releases them.
        if let Some(held) = super::firewall::held_targets(docs) {
            if !held.is_empty() {
                eprintln!(
                    "{}",
                    super::po::tf(
                        "{n} workload(s) stay CLOSED (policy hold): {names} — fix the error above and apply again; the next apply releases them",
                        &[("n", &held.len().to_string()), ("names", &held.join(", "))],
                    )
                );
            }
        }
    }
    result
}

/// One layer of the apply: a Kind and the progress icon announced before it runs.
///
/// The slice of `LAYERS` is this engine's historical apply order, unchanged. What
/// is new (ADR-0088 A4) is that the sequence the apply WALKS is DERIVED from the
/// manifest's reference graph by [`apply_order_for`], with this declaration order
/// only breaking ties — instead of a second hand-kept copy of the dependencies.
struct Layer {
    kind: &'static str,
    icon: &'static str,
}

const LAYERS: &[Layer] = &[
    // The node's own admission ceiling, before ANYTHING else: a stricter policy
    // declared in this very manifest already governs the Container/VM/Pod layers below.
    Layer {
        kind: k::RUNTIME_POLICY,
        icon: "🛡",
    },
    // Secrets early: `Storage.passwordSecret` and `Container.secret` reference them.
    Layer {
        kind: k::SECRET,
        icon: "🔑",
    },
    // Configs right after secrets, for the same reason: `Container.config`
    // references them, and they are the cleartext sibling of the layer above.
    Layer {
        kind: k::CONFIG,
        icon: "🗂",
    },
    Layer {
        kind: k::NETWORK,
        icon: "🌐",
    },
    // A route names TWO networks that have to exist; nothing below depends on it.
    Layer {
        kind: k::NETWORK_ROUTE,
        icon: "🔗",
    },
    // Cluster-native SDN before anything that might attach to it.
    Layer {
        kind: k::NETWORK_ZONE,
        icon: "🗺",
    },
    // Before the volumes: one with `spec.pool` is allocated in a pool in use by then.
    Layer {
        kind: k::STORAGE_POOL,
        icon: "🗄️",
    },
    Layer {
        kind: k::VOLUME,
        icon: "💽",
    },
    // Independent of the volumes; provisions a tenant's S3 identity and a Secret.
    Layer {
        kind: k::OBJECT_STORAGE,
        icon: "🪣",
    },
    Layer {
        kind: k::IMAGE,
        icon: "📦",
    },
    Layer {
        kind: k::APP,
        icon: "🏗",
    },
    Layer {
        kind: k::VM,
        icon: "🖥",
    },
    Layer {
        kind: k::SYSTEM_CONTAINER,
        icon: "🧊",
    },
    Layer {
        kind: k::CONTAINER,
        icon: "📦",
    },
    Layer {
        kind: k::POD,
        icon: "🧩",
    },
    // A point-in-time snapshot of a Volume or a VM: AFTER both, since its target
    // (which it depends on) has to exist first. A storage Kind, but it cannot sit
    // with the early ones — a VM snapshot needs the VM, which comes later.
    Layer {
        kind: k::SNAPSHOT,
        icon: "📸",
    },
    // After the compute Kinds it selects, so its match-count reflects workloads
    // that already exist in this same apply.
    Layer {
        kind: k::SERVICE,
        icon: "🧭",
    },
    // A reservation ledger HTTPRoute claims addresses from; before HTTPRoute.
    Layer {
        kind: k::IPPOOL,
        icon: "🎫",
    },
    // A pinned claim of one address from the pool above; right after it, since
    // the pool it claims from has to exist first.
    Layer {
        kind: k::IP_ADDRESS,
        icon: "📍",
    },
    Layer {
        kind: k::FIREWALL_POLICY,
        icon: "🧱",
    },
    Layer {
        kind: k::NETWORK_ACCESS_RULE,
        icon: "🎯",
    },
    Layer {
        kind: k::NETWORK_GATEWAY,
        icon: "🛰",
    },
    // HTTPRoute needs the backend containers already created (with IP) to resolve
    // the routes; brings up/reloads the L7 reverse-proxy.
    Layer {
        kind: k::HTTP_ROUTE,
        icon: "🔀",
    },
    // Tunnel LAST of all: its `localPort` is typically the HTTPRoute proxy's own port.
    Layer {
        kind: k::GATEWAY,
        icon: "🌍",
    },
    // The node's own scheduling config (ADR-0101, A6): labels, taints, cordon. Near the
    // end so a stack that both declares the node and its workloads sets the node up with
    // the rest; only GitOps follows.
    Layer {
        kind: k::NODE,
        icon: "🏷",
    },
    // ADR-0137, after `Secret` and `RuntimePolicy` — a Pipeline NAMES both, the
    // forge token and the ceiling its `admit` step checks against — and BEFORE
    // `GitOpsSource`, which is what applies what a run proposes. The facts row
    // says exactly this; what was missing was the row here.
    //
    // **This row's absence was a defect that lied.** With `in_stack: true`, a
    // `stack_group` and an `apply_layer` arm but no row here, `apply_order_for`
    // never made the Kind a step: measured 2026-12-14 against the unmodified
    // binary, `plan` promised `Summary: 2 to create`, `apply` printed ZERO bytes
    // and exited 0, no `<root>/pipelines/` was written, and the stack revision
    // recorded `{"ok": true, "summary": {"create": 2}}`. The warning for a Kind
    // the stack does not support never fired, because that warning is for
    // `in_stack: false`. `every_in_stack_kind_is_a_layer` now refuses the state.
    Layer {
        kind: k::PIPELINE,
        icon: "⚙",
    },
    // A pull source LAST of all (ADR-0021): its timer may fire the moment it is written.
    Layer {
        kind: k::GITOPS_SOURCE,
        icon: "🔁",
    },
    // ADR-0141, after even the pull source: a `ComputePlacement` DECIDES and
    // never creates (D1(a)), so nothing in any layer above waits on it and it
    // waits on nothing below. Its `target.manifestRef` points at a FILE, not at
    // a document of this manifest, so it makes no reference edge either — which
    // is why a row at the end cannot reorder an older one.
    //
    // This row is not optional decoration. `apply_order_for` derives the order
    // from this slice alone, so a Kind with `in_stack: true` and no row here is
    // never a step: `apply` prints nothing, exits 0, writes no record, and
    // stores a revision saying `"ok": true`. Measured 2026-12-14 against
    // `kind: Pipeline`, which is in exactly that state on develop.
    Layer {
        kind: k::COMPUTE_PLACEMENT,
        icon: "🧭",
    },
];

/// The index of a layer in [`LAYERS`], or `None` for a Kind that is not a layer of
/// its own. `Ingress` folds into the `HTTPRoute` layer at load (see
/// `output::Layers::run`), so a reference a `kind: Ingress` document carries is
/// attributed to that layer — the one place its documents are ever applied.
fn layer_index(kind: &str) -> Option<usize> {
    let kind = if kind == k::INGRESS {
        k::HTTP_ROUTE
    } else {
        kind
    };
    LAYERS.iter().position(|l| l.kind == kind)
}

/// The progress icon for a layer Kind.
fn layer_icon(kind: &str) -> &'static str {
    LAYERS
        .iter()
        .find(|l| l.kind == kind)
        .map(|l| l.icon)
        .unwrap_or("")
}

/// The manifest's reference graph, as edges between LAYER indices: `(before,
/// after)` means the `before` layer must run before the `after` layer, because a
/// document of the latter NAMES a document of the former. Built from exactly the
/// references `validate_graph` already resolves (`volume_refs` and the per-Kind
/// spec lookups), lifted from resource to Kind.
///
/// Only a reference to a document DECLARED in this same manifest makes an edge: one
/// to a resource that already exists on the machine is applied already, so it
/// constrains nothing. Every edge points to a LOWER `LAYERS` index today — which is
/// what makes the derived order reproduce the historical one — and the graph is
/// acyclic by construction. `refuse_reference_cycle` guards the day `dependsOn`/
/// `outputRef` (catalog v1) let a manifest describe a cycle.
fn reference_edges(docs: &[manifest::ManifestDoc]) -> Vec<(usize, usize)> {
    use std::collections::HashMap;
    // name -> the layer a declared document of that name belongs to.
    let mut owner: HashMap<&str, usize> = HashMap::new();
    for d in docs {
        if let Some(i) = layer_index(&d.kind) {
            owner.entry(d.metadata.name.as_str()).or_insert(i);
        }
    }
    let mut edges: Vec<(usize, usize)> = Vec::new();
    for doc in docs {
        let Some(after) = layer_index(&doc.kind) else {
            continue;
        };
        let dep = |name: &str, edges: &mut Vec<(usize, usize)>| {
            if let Some(&before) = owner.get(name) {
                if before != after {
                    edges.push((before, after));
                }
            }
        };
        match doc.kind.as_str() {
            k::CONTAINER | k::VM | k::POD => {
                if let Some(net) = doc.spec.get("network").and_then(|v| v.as_str()) {
                    dep(net, &mut edges);
                }
                for v in volume_refs(doc) {
                    dep(&v, &mut edges);
                }
                // `Vm.volumes` is a list of `{name, mountPath}` objects, not the
                // docker string syntax `volume_refs` reads.
                if doc.kind == k::VM {
                    if let Some(seq) = doc.spec.get("volumes").and_then(|v| v.as_sequence()) {
                        for vn in seq
                            .iter()
                            .filter_map(|it| it.get("name"))
                            .filter_map(|v| v.as_str())
                        {
                            dep(vn, &mut edges);
                        }
                    }
                }
                if let Some(seq) = doc.spec.get("secret").and_then(|v| v.as_sequence()) {
                    for s in seq.iter().filter_map(|v| v.as_str()) {
                        dep(s, &mut edges);
                    }
                }
            }
            k::VOLUME => {
                let sref = ["nfs", "cifs", "webdav"].iter().find_map(|b| {
                    doc.spec
                        .get(b)
                        .and_then(|v| v.get("passwordSecret"))
                        .and_then(|v| v.as_str())
                });
                if let Some(s) = sref {
                    dep(s, &mut edges);
                }
            }
            k::NETWORK_ROUTE => {
                for side in ["from", "to"] {
                    if let Some(n) = doc.spec.get(side).and_then(|v| v.as_str()) {
                        dep(n, &mut edges);
                    }
                }
            }
            k::FIREWALL_POLICY | k::NETWORK_ACCESS_RULE => {
                if let Some(t) = doc.spec.get("target").and_then(|v| v.as_str()) {
                    dep(t, &mut edges);
                }
            }
            k::HTTP_ROUTE | k::INGRESS => {
                let parsed = if doc.kind == k::INGRESS {
                    super::httproute::ingress_spec_of(doc)
                } else {
                    manifest::spec_of::<super::httproute::HttpRouteSpec>(doc)
                };
                if let Ok(spec) = parsed {
                    if let Some(pool) = &spec.pool {
                        dep(pool, &mut edges);
                    }
                    for rule in &spec.rules {
                        for pr in &rule.paths {
                            // Only a backend on THIS host is a stack object. A
                            // `kubernetes:` backend is a Service in a cluster:
                            // nothing in this stack creates it, so it is no
                            // edge — and making one would invent a dependency
                            // on an object the stack cannot order.
                            if let Some(svc) = &pr.backend.service {
                                dep(svc, &mut edges);
                            }
                        }
                    }
                    if let Some(tls) = &spec.tls {
                        if tls.mode.as_deref() == Some("secretRef") {
                            if let Some(s) = &tls.secret_ref {
                                dep(s, &mut edges);
                            }
                        }
                    }
                }
            }
            // An IPAddress claims from its `pool`, so the IPPool must apply first.
            k::IP_ADDRESS => {
                if let Ok(spec) = manifest::spec_of::<super::ipaddress::IpAddressSpec>(doc) {
                    dep(&spec.pool, &mut edges);
                }
            }
            // A Snapshot depends on its target (a VM or a Volume), which must
            // apply first — `dep` resolves the name to whatever layer declares it.
            k::SNAPSHOT => {
                if let Ok(spec) = manifest::spec_of::<super::snapshot::SnapshotSpec>(doc) {
                    dep(&spec.target_name, &mut edges);
                }
            }
            _ => {}
        }
    }
    edges
}

/// Deterministic topological sort of `n` nodes. `preds[i]` lists the nodes that
/// must come BEFORE node `i`. Ties are broken by index, so a graph whose every edge
/// points to a lower index sorts straight back into `0..n` — the property the apply
/// order relies on to stay byte-for-byte what it always was. `Err` returns ONE
/// cycle, as a path of node indices that ends where it began.
fn toposort(n: usize, preds: &[Vec<usize>]) -> std::result::Result<Vec<usize>, Vec<usize>> {
    use std::collections::BTreeSet;
    let uniq: Vec<BTreeSet<usize>> = preds.iter().map(|p| p.iter().copied().collect()).collect();
    let mut indeg: Vec<usize> = uniq.iter().map(|p| p.len()).collect();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, ps) in uniq.iter().enumerate() {
        for &p in ps {
            succ[p].push(i);
        }
    }
    let mut placed = vec![false; n];
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let Some(next) = (0..n).find(|&i| !placed[i] && indeg[i] == 0) else {
            break;
        };
        placed[next] = true;
        out.push(next);
        for &s in &succ[next] {
            indeg[s] = indeg[s].saturating_sub(1);
        }
    }
    if out.len() == n {
        Ok(out)
    } else {
        Err(find_cycle(n, preds, &placed))
    }
}

/// Extracts one cycle from the nodes the sort could not place — each of them is on,
/// or leads into, a cycle. Walks predecessor edges among the unplaced nodes until a
/// node repeats, then returns the loop (first node repeated at the end).
fn find_cycle(n: usize, preds: &[Vec<usize>], placed: &[bool]) -> Vec<usize> {
    let start = (0..n)
        .find(|&i| !placed[i])
        .expect("a cycle exists when a node is unplaced");
    let mut path: Vec<usize> = Vec::new();
    let mut seen = vec![false; n];
    let mut cur = start;
    loop {
        if seen[cur] {
            let at = path.iter().position(|&x| x == cur).unwrap_or(0);
            let mut cyc = path[at..].to_vec();
            cyc.push(cur);
            return cyc;
        }
        seen[cur] = true;
        path.push(cur);
        match preds[cur].iter().copied().find(|&p| !placed[p]) {
            Some(p) => cur = p,
            None => return path,
        }
    }
}

/// The apply order for this manifest: the [`LAYERS`], topologically sorted by the
/// reference graph ([`reference_edges`]) with the declaration order breaking ties.
/// `Err` gives the reference cycle as the Kind names on its path.
fn apply_order_for(
    docs: &[manifest::ManifestDoc],
) -> std::result::Result<Vec<&'static str>, Vec<&'static str>> {
    let n = LAYERS.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (before, after) in reference_edges(docs) {
        preds[after].push(before);
    }
    match toposort(n, &preds) {
        Ok(order) => Ok(order.into_iter().map(|i| LAYERS[i].kind).collect()),
        Err(cycle) => Err(cycle.into_iter().map(|i| LAYERS[i].kind).collect()),
    }
}

/// Refuses a manifest whose reference graph has a cycle, naming the path that forms
/// it. Shared by `stack plan` and the `apply` gate so the preview cannot answer
/// differently from the apply. Today the reference graph is acyclic by construction
/// — this is the guard ADR-0088 A4 installs for when `dependsOn`/`outputRef`
/// (catalog v1) let a manifest describe one.
pub(crate) fn refuse_reference_cycle(docs: &[manifest::ManifestDoc]) -> Result<()> {
    if let Err(cycle) = apply_order_for(docs) {
        let path = cycle.join(" -> ");
        return Err(delonix_model::Error::Invalid(super::po::tf(
            "stack: a reference cycle prevents ordering the apply: {path} (each Kind needs the next applied first; break the cycle)",
            &[("path", &path)],
        )));
    }
    Ok(())
}

/// Applies ALL documents of one Kind (one layer). Each per-Kind `apply` filters the
/// documents itself, so a layer whose Kind is absent from the manifest is a silent
/// no-op — which is why `run_layers_inner` walks every layer, present or not, exactly
/// as the straight-line pass always did. This match and [`LAYERS`] are the same list.
fn apply_layer(kind: &str, docs: &[manifest::ManifestDoc], base: &std::path::Path) -> Result<()> {
    match kind {
        k::RUNTIME_POLICY => super::policy::apply(docs),
        k::SECRET => super::secret::apply(docs, base),
        k::CONFIG => super::config_kind::apply(docs, base),
        k::PIPELINE => super::pipeline::apply(docs, base),
        k::COMPUTE_PLACEMENT => super::compute_placement::apply(docs, base),
        k::NETWORK => super::network::apply(docs),
        k::NETWORK_ROUTE => super::netroute::apply(docs),
        k::NETWORK_ZONE => super::network_zone::apply(docs),
        k::STORAGE_POOL => super::storage_pool::apply(docs),
        k::VOLUME => super::volume::apply(docs),
        k::OBJECT_STORAGE => super::objectstorage::apply(docs),
        k::IMAGE => super::image::apply(docs),
        k::APP => super::app::apply(docs),
        k::VM => super::vm::apply(docs, base),
        k::SYSTEM_CONTAINER => super::system_container::apply(docs),
        k::CONTAINER => super::container::apply(docs),
        k::POD => super::pod::apply(docs),
        k::SERVICE => super::service::apply(docs),
        k::IPPOOL => super::ippool::apply(docs),
        k::IP_ADDRESS => super::ipaddress::apply(docs),
        k::SNAPSHOT => super::snapshot::apply(docs),
        k::FIREWALL_POLICY => super::firewall::apply(docs),
        k::NETWORK_ACCESS_RULE => super::network_access_rule::apply(docs),
        k::NETWORK_GATEWAY => super::network_gateway::apply(docs),
        k::HTTP_ROUTE => super::httproute::apply(docs),
        k::GATEWAY => super::tunnel::apply(docs),
        k::NODE => super::node::apply(docs),
        k::GITOPS_SOURCE => super::gitops::apply(docs),
        other => unreachable!("a layer with no applier: {other}"),
    }
}

/// The resolution steps that ride on a specific layer rather than being layers of
/// their own, kept at their historical position. Run unconditionally after their
/// layer — each is a no-op when it has nothing to do — exactly as before.
fn run_post_layer(kind: &str, docs: &[manifest::ManifestDoc]) -> Result<()> {
    match kind {
        // A NetworkZone reservation naming a workload (`VirtualMachine/<name>`,
        // ADR-0063 D3.3) cannot resolve the VM's MAC until the VM layer has run.
        // A no-op whenever nothing is held.
        k::VM => super::network_zone::ensure_workload_reservations(docs),
        // The workloads these policies govern were created closed; the policy is in
        // place now, so they open — to exactly what it says (ADR-0069).
        k::NETWORK_ACCESS_RULE => {
            let released = super::firewall::release_policy_holds(docs)?
                + super::firewall::release_vm_holds(docs)?
                + super::firewall::release_system_container_holds(docs)?;
            if released > 0 {
                println!(
                    "{}",
                    super::po::tf(
                        "{n} workload(s) opened: their policy is in place",
                        &[("n", &released.to_string())],
                    )
                );
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn run_layers_inner(
    layers: &mut super::output::Layers,
    docs: &[manifest::ManifestDoc],
    base: &std::path::Path,
    rolling: &[String],
) -> Result<()> {
    // The sequence is DERIVED from the manifest's reference graph (ADR-0088 A4), not
    // a hand-kept list: `apply_order_for` topologically sorts the LAYERS by which
    // references which, with the historical declaration order breaking ties — so this
    // is byte-for-byte the order the apply always had, now a CONSEQUENCE of the
    // dependencies rather than a copy of them. The cycle case was already refused by
    // `decide`/`plan`; reaching it here is a bug, reported rather than panicked.
    let order = apply_order_for(docs).map_err(|cycle| {
        delonix_model::Error::Invalid(super::po::tf(
            "stack: a reference cycle prevents ordering the apply: {path}",
            &[("path", &cycle.join(" -> "))],
        ))
    })?;
    for (i, kind) in order.iter().enumerate() {
        let kind = *kind;
        let row = layers
            .run(kind, layer_icon(kind), || {
                // A rolling replace happens IN the Pod layer, after everything the
                // pods reference exists, and before the layer creates the rest.
                if kind == k::POD && !rolling.is_empty() {
                    roll_pods(docs, rolling)?;
                }
                apply_layer(kind, docs, base)
            })
            .and_then(|()| run_post_layer(kind, docs));
        // The barrier (ADR-0134 O-F3): a layer that fails stops the apply before
        // the next Kind, because a later row may depend on the one that failed —
        // and what it did not reach is NAMED instead of being left to look
        // healthy. The failure itself passes through unchanged.
        if let Err(e) = row {
            report_unattempted(&order[i + 1..], docs);
            return Err(e);
        }
    }
    Ok(())
}

/// What a stopped apply did NOT reach: each Kind after the one that failed,
/// with the documents it would have applied, in document order.
///
/// ADR-0134 D-core: «a pass must say what it did not reach — a resource left
/// unattempted because the row before it failed is reported as unattempted, not
/// as healthy. Silence about unattempted work is how «it converged» becomes
/// untrue.»
///
/// A Kind with nothing declared is not mentioned. That is the silence
/// [`super::output::Layers::run`] already keeps for an empty layer — it prints
/// no line at all for one — and listing the empty Kinds here would bury the few
/// that have work under rows of zeros: a stack declaring two Kinds would report
/// thirty.
fn unattempted_of(rest: &[&str], docs: &[manifest::ManifestDoc]) -> Vec<(String, Vec<String>)> {
    rest.iter()
        .filter_map(|kind| {
            let names: Vec<String> = docs
                .iter()
                // `Ingress` folds into the HTTPRoute layer at load, which is
                // where `Layers::run` counts it too: an Ingress left unapplied
                // has to be named under the layer that would have applied it,
                // not under a layer that does not run.
                .filter(|d| d.kind == *kind || (*kind == k::HTTP_ROUTE && d.kind == k::INGRESS))
                .map(manifest::plan_name)
                .collect();
            (!names.is_empty()).then(|| ((*kind).to_string(), names))
        })
        .collect()
}

/// Prints what the apply did not reach and writes it to the node's journal; the
/// caller then returns the failure unchanged.
///
/// Nothing is printed when the layer that failed was the last one with work —
/// there is no unattempted resource to warn about, and a line saying so would
/// be noise on every ordinary failure of the last layer.
fn report_unattempted(rest: &[&str], docs: &[manifest::ManifestDoc]) {
    let left = unattempted_of(rest, docs);
    if left.is_empty() {
        return;
    }
    let root = super::util::state_root();
    for (kind, names) in &left {
        // The journal gets one row per Kind, not one per document: the detail
        // carries the count, and `stack revision` already holds the documents.
        delonix_node::events::emit(
            &root,
            "stack",
            "apply-unattempted",
            kind,
            kind,
            Some(&format!("{} document(s)", names.len())),
        );
    }
    let shown = left
        .iter()
        .map(|(kind, names)| format!("{kind} ({}): {}", names.len(), names.join(", ")))
        .collect::<Vec<_>>()
        .join("; ");
    super::output::warn(&super::po::tf(
        "not reached, because the layer above stopped the apply — unattempted, not healthy: {left}",
        &[("left", &shown)],
    ));
}
/// Destroys what this apply recreates, FIRST — except the Pod instances whose
/// strategy is `RollingUpdate` (ADR-0123 D2): those are returned, to be
/// replaced batch by batch in the Pod layer by [`roll_pods`].
fn destroy_for_replace(changes: &[Change], docs: &[manifest::ManifestDoc]) -> Result<Vec<String>> {
    let mut rolling = Vec::new();
    for c in changes.iter().filter(|c| c.action == Action::Replace) {
        if c.kind == k::POD && rollout_of(docs, &c.name).is_some() {
            rolling.push(c.name.clone());
            continue;
        }
        println!(
            "{}",
            super::po::tf(
                "{kind}/{name}: recreating",
                &[("kind", &c.kind), ("name", &c.name)],
            )
        );
        destroy_one(&c.kind, &c.name)?;
    }
    Ok(rolling)
}

/// The batch size of a Pod instance under `RollingUpdate`, read off the
/// annotation the lowering put on it; `None` for `Recreate` or a Pod that is
/// not an instance of a replicated one.
fn rollout_of(docs: &[manifest::ManifestDoc], name: &str) -> Option<usize> {
    docs.iter()
        .find(|d| d.kind == k::POD && manifest::plan_name(d) == name)?
        .metadata
        .annotations
        .get(super::application::ROLLOUT)?
        .strip_prefix("rolling:")?
        .parse()
        .ok()
}

/// How long one batch of a rolling replace may take to be ready before the
/// rollout stops. Kubernetes' `progressDeadlineSeconds` defaults to 600.
pub(crate) const ROLLOUT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

/// Replaces the `rolling` Pod instances batch by batch (ADR-0123 D2): each
/// batch is destroyed, created and waited on until ready before the next one
/// goes, so at most `maxUnavailable` instances of a Pod are down at once. A
/// batch that is not ready in time stops the rollout there, and the instances
/// not reached yet keep running the previous spec.
fn roll_pods(docs: &[manifest::ManifestDoc], rolling: &[String]) -> Result<()> {
    for (of, batch, names) in rollout_groups(docs, rolling) {
        let total = names.len();
        let mut done = 0;
        for chunk in names.chunks(batch) {
            for n in chunk {
                println!(
                    "{}",
                    super::po::tf(
                        "Pod/{name}: recreating, {n} at a time",
                        &[("name", n), ("n", &batch.to_string())],
                    )
                );
                destroy_one(k::POD, n)?;
            }
            super::pod::apply_only(docs, Some(chunk))?;
            wait_pods_ready(docs, chunk).map_err(|pending| delonix_model::Error::Runtime {
                context: "stack",
                message: super::po::tf(
                    "Pod/{pending}: not ready after {secs} s — the rollout of '{of}' stopped with {done} of {total} instances replaced; the others still run the previous spec",
                    &[
                        ("pending", &pending),
                        ("secs", &ROLLOUT_DEADLINE.as_secs().to_string()),
                        ("of", &of),
                        ("done", &done.to_string()),
                        ("total", &total.to_string()),
                    ],
                ),
            })?;
            done += chunk.len();
        }
    }
    Ok(())
}

/// The rolling instances grouped by the Pod they are instances of, with that
/// Pod's batch size: groups in manifest order, instances in index order (the
/// lowering's). PURE.
fn rollout_groups(
    docs: &[manifest::ManifestDoc],
    rolling: &[String],
) -> Vec<(String, usize, Vec<String>)> {
    let mut groups: Vec<(String, usize, Vec<String>)> = Vec::new();
    for d in docs.iter().filter(|d| d.kind == k::POD) {
        let name = manifest::plan_name(d);
        if !rolling.contains(&name) {
            continue;
        }
        let of = d
            .metadata
            .annotations
            .get(super::application::REPLICA_OF)
            .cloned()
            .unwrap_or_else(|| name.clone());
        let batch = rollout_of(docs, &name).unwrap_or(1).max(1);
        match groups.iter_mut().find(|(g, _, _)| *g == of) {
            Some((_, _, names)) => names.push(name),
            None => groups.push((of, batch, vec![name])),
        }
    }
    groups
}

/// Waits until every Pod in `names` is ready by the same test `stack wait`
/// uses; `Err` names the first one still pending at the deadline.
fn wait_pods_ready(
    docs: &[manifest::ManifestDoc],
    names: &[String],
) -> std::result::Result<(), String> {
    let start = std::time::Instant::now();
    loop {
        let containers = super::util::open_stores()
            .ok()
            .and_then(|(_, s)| s.list().ok())
            .unwrap_or_default();
        let pending = names.iter().find(|n| {
            let Some(doc) = docs
                .iter()
                .find(|d| d.kind == k::POD && manifest::plan_name(d) == **n)
            else {
                return false;
            };
            let (present, status) = presence(k::POD, doc, &containers);
            !is_ready(&present, k::POD, &status)
        });
        match pending {
            None => return Ok(()),
            Some(n) if start.elapsed() >= ROLLOUT_DEADLINE => return Err(n.clone()),
            Some(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
        }
    }
}

// Which Kinds `destroy_one` actually removes is the `teardown` column of
// `cmd::kinds` (`has_teardown`). The `match` below cannot be inspected by a
// test, so what is guaranteed is the pairing: no converging Kind reaches a
// `--prune` or a `destroy` only to be refused halfway through.

/// Why a converging Kind has NO automatic teardown.
///
/// Same shape and same reason as `not_converged_reason`: «not implemented» reads
/// as an oversight, and for each of these it is a property of the resource. A
/// Kind that converges, is ownable and lands here would be a real gap — the
/// prune promises to remove it and the destroy refuses mid-run — which is what
/// the paired test exists to catch.
/// `None` means «this Kind IS torn down» — the answer for everything in
/// the `teardown` column of `cmd::kinds`.
pub(crate) fn no_teardown_reason(kind: &str) -> Option<&'static str> {
    Some(match kind {
        // Lowering the node's admission ceiling must never be a side effect of
        // a manifest simply no longer mentioning it — `stack destroy`/
        // `--prune` would silently reopen the node the moment somebody
        // deletes a line. The only way down is `delonix policy unset`.
        k::RUNTIME_POLICY => {
            "lowering the node's security ceiling is never automatic — `stack destroy`/`--prune` \
             would silently reopen it the moment a manifest stops declaring it. Use \
             `delonix policy unset` to remove it on purpose"
        }
        // It has no record of its own (it lives on the target's `ContainerFw`),
        // so when `target`/`direction` change the OLD target is written down
        // nowhere — the manifest holds the new one. Leaving stale rules on a
        // container nobody is looking at any more is the worst outcome
        // available, so the user is told exactly what to run.
        k::FIREWALL_POLICY => {
            "changing `target` or `direction` cannot be undone automatically — the \
             previous target keeps its rules, because a policy has no record of its own (it lives \
             on the target's). Clear them by hand with `delonix net ingress clear <old-target>` \
             (or `net egress clear`), then apply again"
        }
        // Shared content-addressed cache: not ownable, so it never reaches a
        // prune or a destroy, and a `Replace` is just a pull.
        k::IMAGE => "an image is shared content-addressed cache, owned by no stack",
        k::OBJECT_STORAGE => {
            "an object store holds a tenant's S3 data — removing it because a manifest stops \
             naming it would orphan the buckets and objects. Remove the S3 identity on purpose \
             with `radosgw-admin user rm`, and the generated credentials with `delonix secret rm`"
        }
        k::SECRET => {
            "a secret has no record of ownership to stamp, so no stack prunes or destroys it; \
             remove one on purpose with `delonix secret rm`"
        }
        k::CONFIG => {
            "a config has no record of ownership to stamp, so no stack prunes or destroys it; \
             remove one on purpose with `delonix delete config <name>`"
        }
        k::APP => "an App's output is an image — shared content-addressed cache, owned by no stack",
        // The node's own config (ADR-0101): a singleton the engine never destroys.
        // Dropping the record because a manifest stops naming it would silently
        // uncordon or relabel the live node — the opposite of what a `destroy`/
        // `--prune` should risk. Change it on purpose with `kind: Node` or the
        // `node/v1` `SetNode*` RPCs.
        k::NODE => {
            "a node's own scheduling config is a singleton, owned by no stack; dropping it because \
             a manifest stops naming it would silently uncordon or relabel the live node. Change it \
             on purpose with `kind: Node` or the node API's `SetNode*` calls"
        }
        // A tunnel's record is keyed by a live agent.
        k::GATEWAY => "a tunnel has no labels to stamp ownership on",
        _ => return None,
    })
}

/// Destroys ONE resource of a converging Kind.
///
/// Deliberately the single place that removes anything: `--replace`, `--prune`
/// and `destroy` all come through here, so there is no chance of three subtly
/// different teardown paths — which is how a resource ends up half-removed in
/// one of them.
fn destroy_one(kind: &str, name: &str) -> Result<()> {
    // The list decides, the `match` only executes. Asking it first is what keeps
    // the two from drifting: a Kind added to one and not the other now fails
    // here, loudly, instead of being silently skipped or silently refused.
    if !super::kinds::has_teardown(kind) {
        return Err(delonix_model::Error::Invalid(
            match no_teardown_reason(kind) {
                Some(why) => format!("{kind}/{name}: {}", super::po::t(why)),
                None => {
                    format!("{kind}/{name}: removing this Kind declaratively is not implemented")
                }
            },
        ));
    }
    match kind {
        k::CONTAINER => super::container::remove_for_replace(name),
        k::VOLUME => super::volume::remove_for_replace(name),
        k::NETWORK => super::network::remove_for_replace(name),
        k::NETWORK_ROUTE => super::netroute::remove_for_replace(name),
        k::SERVICE => super::service::remove_for_replace(name),
        k::IPPOOL => super::ippool::remove_for_replace(name),
        k::IP_ADDRESS => super::ipaddress::remove_for_replace(name),
        k::SNAPSHOT => super::snapshot::remove_for_replace(name),
        k::STORAGE_POOL => super::storage_pool::remove_for_replace(name),
        k::HTTP_ROUTE | k::INGRESS => super::httproute::remove_for_prune(name),
        k::POD => super::pod::remove_pod(name, true),
        k::VM => super::vm::remove_for_replace(name),
        k::NETWORK_ACCESS_RULE => super::network_access_rule::remove_for_replace(name),
        k::NETWORK_GATEWAY => super::network_gateway::remove_for_replace(name),
        k::NETWORK_ZONE => super::network_zone::remove_for_replace(name),
        k::PIPELINE => super::pipeline::remove_for_replace(name),
        k::COMPUTE_PLACEMENT => super::compute_placement::remove_for_replace(name),
        k::SYSTEM_CONTAINER => super::system_container::remove_for_replace(name),
        k::GITOPS_SOURCE => super::gitops::remove_for_replace(name),
        // Unreachable: the guard above already refused everything outside
        // the `teardown` column. Kept so flipping that column without an arm
        // here fails instead of silently doing nothing.
        other => Err(delonix_model::Error::Invalid(format!(
            "{other}/{name}: cmd::kinds says it has teardown but `destroy_one` has no arm for it"
        ))),
    }
}

/// The order in which resources are torn down: the REVERSE of the order they
/// are created in.
///
/// Removing a network while containers are still attached to it, or a volume
/// while a container still mounts it, is how a teardown leaves a mess behind.
/// `cmd::kinds` already encodes the dependency order for creation; reversing it is
/// the only correct teardown order, and deriving it instead of writing a second
/// list means the two cannot drift apart.
fn teardown_order(changes: &[Change]) -> Vec<&Change> {
    let mut out: Vec<&Change> = Vec::new();
    for kind in super::kinds::stack_kinds().rev() {
        out.extend(changes.iter().filter(|c| c.kind == kind));
    }
    out
}

/// Removes what this stack owns and the manifest no longer declares.
///
/// Never runs unless asked for. An `apply` that deletes without being told to is
/// the failure that destroys trust in an IaC tool, and no amount of correctness
/// elsewhere makes up for it.
pub(crate) fn prune(changes: &[Change]) -> Result<()> {
    let doomed: Vec<&Change> = teardown_order(changes)
        .into_iter()
        .filter(|c| c.action == Action::Delete)
        .collect();
    for c in doomed {
        println!(
            "{}",
            super::po::tf(
                "{kind}/{name}: removing (no longer in the manifest)",
                &[("kind", &c.kind), ("name", &c.name)],
            )
        );
        destroy_one(&c.kind, &c.name)?;
    }
    Ok(())
}

/// `stack prune` — [`prune`]'s work, reachable without an `apply`.
///
/// Builds the same plan `apply` builds and keeps only its `Delete` changes, so
/// the answer to "what does this stack own that the file no longer declares" is
/// computed in ONE place. A second notion of ownership is how `destroy` and
/// `apply --prune` would start disagreeing about the same manifest.
fn prune_cmd(file: Option<PathBuf>, name: Option<String>, dry_run: bool) -> Result<()> {
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load(&path)?;
    let stack = stack_name(&path, name.as_deref());
    super::gitops::refuse_self_target(&docs, &stack, super::gitops::Applier::Operator)?;
    let changes = build_plan(&docs, &stack)?;
    let doomed: Vec<&Change> = teardown_order(&changes)
        .into_iter()
        .filter(|c| c.action == Action::Delete)
        .collect();
    if doomed.is_empty() {
        println!(
            "{}",
            super::po::tf(
                "stack \"{stack}\" declares everything it owns — nothing to prune",
                &[("stack", &stack)],
            )
        );
        // Not an error, for the same reason `destroy` is not: a prune that is
        // already done has to succeed, or no teardown script can call it twice.
        return Ok(());
    }
    if dry_run {
        println!(
            "{}",
            super::po::tf(
                "stack \"{stack}\" would remove {n} resource(s):",
                &[("stack", &stack), ("n", &doomed.len().to_string())],
            )
        );
        for c in doomed {
            println!("  -   {}/{}", c.kind, c.name);
        }
        return Ok(());
    }
    // Serialise against a concurrent apply/destroy of the same stack (ADR-0088
    // A5); held until prune returns.
    let _prune_lock = delonix_state::PathLock::acquire(&super::revision::apply_lock_path(
        &super::util::state_root(),
        &stack,
    ))?;
    prune(&changes)
}

/// Whether a `destroy` leaves this Kind to the workload it governs.
///
/// A `NetworkPolicy` has no record of its own: it lives on its target, and the plan
/// reads the TARGET's owner as the policy's. So one that a destroy finds owned by the
/// stack governs only workloads that same destroy removes. Asking [`destroy_one`]
/// for it instead was refused halfway, and every workload stayed running. Clearing it
/// first would open a closed workload for as long as the rest of the teardown takes.
fn goes_with_its_target(kind: &str) -> bool {
    kind == k::FIREWALL_POLICY
}

/// `stack destroy` — removes everything this stack owns.
///
/// Ownership comes from the `delonix.io/stack` label, so a resource created by
/// hand, or belonging to another stack, is never touched. That is also why the
/// candidate list is computed against an EMPTY desired set: «nothing is
/// declared any more» is exactly what a destroy means, and it reuses the same
/// planner rather than a second, divergent notion of what belongs to a stack.
fn destroy(file: Option<PathBuf>, name: Option<String>, dry_run: bool) -> Result<()> {
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load(&path)?;
    let stack = stack_name(&path, name.as_deref());
    let (changes, kept): (Vec<Change>, Vec<Change>) =
        reconcile::plan(&[], &actual_for(&docs, Some(&stack))?, &stack)
            .into_iter()
            .filter(|c| c.action == Action::Delete || c.action == Action::NoOp)
            .partition(|c| c.action == Action::Delete);
    let (with_target, changes): (Vec<Change>, Vec<Change>) = changes
        .into_iter()
        .partition(|c| goes_with_its_target(&c.kind));
    // What the stack owns and a destroy leaves — a protected resource, or a
    // Volume whose `reclaimPolicy` is `Retain` — is said, so a teardown never
    // reads as complete while data stays behind.
    for c in &kept {
        println!(
            "{}",
            super::po::tf(
                "{kind}/{name}: kept — {reason}",
                &[
                    ("kind", &c.kind),
                    ("name", &c.name),
                    ("reason", c.reason.as_deref().unwrap_or_default()),
                ],
            )
        );
    }
    if changes.is_empty() {
        let text = if kept.is_empty() {
            super::po::tf(
                "stack \"{stack}\" owns nothing — nothing to remove",
                &[("stack", &stack)],
            )
        } else {
            super::po::tf(
                "stack \"{stack}\": nothing to remove besides what is kept",
                &[("stack", &stack)],
            )
        };
        println!("{text}");
        // Deliberately not an error: a destroy of an already-destroyed stack
        // succeeding is what makes it safe to put in a teardown script.
        return Ok(());
    }
    for c in &with_target {
        println!(
            "{}",
            super::po::tf(
                "{kind}/{name}: goes with the workload it governs, and stays in force until then",
                &[("kind", &c.kind), ("name", &c.name)],
            )
        );
    }
    let ordered = teardown_order(&changes);
    if dry_run {
        println!(
            "{}",
            super::po::tf(
                "stack \"{stack}\" would remove {n} resource(s):",
                &[("stack", &stack), ("n", &ordered.len().to_string())],
            )
        );
        for c in ordered {
            println!("  -   {}/{}", c.kind, c.name);
        }
        return Ok(());
    }
    // Serialise against a concurrent apply/prune of the same stack (ADR-0088 A5);
    // held until the teardown finishes.
    let _destroy_lock = delonix_state::PathLock::acquire(&super::revision::apply_lock_path(
        &super::util::state_root(),
        &stack,
    ))?;
    for c in ordered {
        println!(
            "{}",
            super::po::tf(
                "{kind}/{name}: removing",
                &[("kind", &c.kind), ("name", &c.name)],
            )
        );
        destroy_one(&c.kind, &c.name)?;
    }
    Ok(())
}

/// Applies the hot changes and records ownership + the applied spec.
///
/// The stamp is written for EVERY converging resource the manifest declares,
/// including the ones that came out `NoOp` — a resource created by an older
/// version has no stamp, and without one it would be re-adopted on every run and
/// could never be pruned.
fn converge_and_stamp(
    docs: &[manifest::ManifestDoc],
    stack: &str,
    changes: &[Change],
) -> Result<()> {
    for c in changes {
        // **An ADOPTION changes owner, and changing owner is what authorises
        // the destruction — so it is said out loud.**
        //
        // `plan` already said it ("exists and belongs to no stack — will be
        // taken over"); `apply` said nothing, and the only line that came out
        // was the per-Kind handler's: `already exists, nothing to do`. Measured
        // 2026-09-10 in an isolated root: a container created BY HAND
        // (`container run -d --name meu-container`), a manifest declaring that
        // name, and `stack apply` answering "already exists, nothing to do" —
        // while stamping `delonix.io/stack` on it. The `stack destroy` that
        // followed took it, asking nothing (the manifest IS the authorisation,
        // by design).
        //
        // So the step where somebody else's resource becomes destroyable by
        // this stack announced itself as "nothing to do". Whoever runs `plan`
        // first sees it; whoever applies straight away did not.
        if c.action == Action::Adopt {
            println!(
                "{}",
                super::po::tf(
                    "{kind}/{name}: adopted — it belonged to no stack, and a `destroy` or `apply --prune` of '{stack}' now removes it",
                    &[("kind", &c.kind), ("name", &c.name), ("stack", stack)],
                )
            );
        }
        if !super::kinds::converges(&c.kind) {
            continue;
        }
        // A VM brought back across a reboot by `reboot_for_converge` still has
        // its other changed fields (labels, credentials) to write — the hot
        // path, which skips the reboot-class fields already applied.
        if c.action == Action::Reboot && c.kind == k::VM {
            super::vm::converge(&c.name, &c.diffs)?;
        }
        if c.action == Action::Update {
            for line in update_lines(c) {
                println!("{line}");
            }
            match c.kind.as_str() {
                // Same shape as `FIREWALL_POLICY`/`IPPOOL` just below: applying
                // already fully overwrites `policy.json`, so converging IS
                // applying.
                k::RUNTIME_POLICY => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "RuntimePolicy/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::policy::converge_doc(doc)?
                }
                k::CONTAINER => super::container::converge(&c.name, &c.diffs)?,
                k::VOLUME => super::volume::converge(&c.name, &c.diffs)?,
                // Every comparable field of an object store converges hot by
                // re-materializing WHOLE — the same shape as `RuntimePolicy`
                // above, needing the document rather than the diff list.
                k::OBJECT_STORAGE => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "ObjectStorage/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::objectstorage::converge_doc(doc)?
                }
                k::VM => super::vm::converge(&c.name, &c.diffs)?,
                k::NETWORK => super::network::converge(&c.name, &c.diffs)?,
                k::IMAGE => super::image::converge(&c.name, &c.diffs)?,
                // The Secret layer of this same apply already wrote the new
                // values (it runs before this step), and it is what reports the
                // rotation by key name. The Config layer does the same.
                k::SECRET | k::CONFIG => {}
                // A firewall policy re-applies WHOLE: `apply_fw_doc` already
                // replaces the entire direction, so there is no per-field path
                // to write — and writing one would be a second way to build the
                // same nft chain, which is how two ways start to disagree.
                k::FIREWALL_POLICY => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "FirewallPolicy/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::firewall::converge_doc(doc)?
                }
                // Same rationale as `FIREWALL_POLICY` just above: applying is
                // already convergence (find-and-replace by `origin`).
                k::NETWORK_ACCESS_RULE => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "NetworkAccessRule/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::network_access_rule::converge_doc(doc)?
                }
                // Same shape again: `service::apply_one` already fully
                // overwrites the registry entry, so converging is applying.
                k::SERVICE => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "Service/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::service::converge_doc(doc)?
                }
                // Same shape again: `network_gateway::apply_one` already fully
                // re-ensures the declared aliases/rules, so converging is applying.
                k::NETWORK_GATEWAY => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "NetworkGateway/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::network_gateway::converge_doc(doc)?
                }
                // Same shape again: `network_zone::apply_one` already fully
                // re-ensures the declared zone/vnets, so converging is applying.
                // `apply_one` resizes the hot fields in place; an `Update`
                // carries only those (`hot_fields`).
                k::SYSTEM_CONTAINER => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "SystemContainer/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::system_container::converge_doc(doc)?
                }
                k::NETWORK_ZONE => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "NetworkZone/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::network_zone::converge_doc(doc)?
                }
                k::IPPOOL => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "IPPool/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::ippool::converge_doc(doc)?
                }
                k::IP_ADDRESS => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "IPAddress/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::ipaddress::converge_doc(doc)?
                }
                // `snapshot::apply_one` re-points (removes the old artifact) and
                // re-ensures the new one, so converging IS applying.
                k::SNAPSHOT => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "Snapshot/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::snapshot::converge_doc(doc)?
                }
                k::STORAGE_POOL => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && d.metadata.name == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "StoragePool/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::storage_pool::converge_doc(doc)?
                }
                // Same shape as a firewall policy: `apply_one` is already
                // idempotent and updates the record in place, so converging IS
                // applying — a per-field path would be a second way to write the
                // same record.
                // The proxy config is COLLECTIVE: there is no per-document
                // apply to call, so converging one route means recomposing the
                // whole thing — which is what `apply` does, and it SIGHUPs the
                // live proxy instead of restarting it.
                k::HTTP_ROUTE | k::INGRESS => super::httproute::converge_all(docs)?,
                // Same shape as `SERVICE`: applying rewrites the record and the
                // timer, so converging is applying.
                k::GITOPS_SOURCE => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "GitOpsSource/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::gitops::converge_doc(doc)?
                }
                // ADR-0137 F3: applying rewrites the record and re-arms the
                // timer, so converging is applying — the GitOpsSource shape.
                k::PIPELINE => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "Pipeline/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::pipeline::converge_doc(doc)?
                }
                k::GATEWAY => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "Tunnel/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::tunnel::converge_doc(doc)?
                }
                // `node::apply_one` rewrites the shared record in place (nothing is
                // recreated), so converging a Node IS applying it.
                k::NODE => {
                    let doc = docs
                        .iter()
                        .find(|d| d.kind == c.kind && manifest::plan_name(d) == c.name)
                        .ok_or_else(|| {
                            delonix_model::Error::Invalid(format!(
                                "Node/{}: not in the manifest",
                                c.name
                            ))
                        })?;
                    super::node::converge_doc(doc)?
                }
                // A Pod has no hot field at all, so the planner can never emit
                // `Update` for one. Saying so beats a silent no-op if that ever
                // changes.
                other => {
                    return Err(delonix_model::Error::Invalid(format!(
                        "{other}/{}: no live update path",
                        c.name
                    )));
                }
            }
        }
    }
    // Re-derive the desired fields from the manifest (not from the plan): the
    // stamp must record what was ASKED for, which is also what the next run will
    // compare against.
    // What this apply CREATED — fresh, or destroyed and rebuilt — is the only
    // thing whose creation record may be (re)written.
    let created: std::collections::BTreeSet<(String, String)> = changes
        .iter()
        .filter(|c| matches!(c.action, Action::Create | Action::Replace))
        .map(|c| (c.kind.clone(), c.name.clone()))
        .collect();
    stamp_all(docs, stack, None, &created)?;
    Ok(())
}

/// The manifest document of a resource this apply created, if it did.
fn created_doc<'a>(
    docs: &'a [manifest::ManifestDoc],
    created: &std::collections::BTreeSet<(String, String)>,
    kind: &str,
    name: &str,
) -> Option<&'a manifest::ManifestDoc> {
    if !created.contains(&(kind.to_string(), name.to_string())) {
        return None;
    }
    docs.iter()
        .find(|d| d.kind == kind && manifest::plan_name(d) == name)
}

/// Stamps ownership + last-applied on what the manifest declares.
///
/// `only` restricts it to a set of `(kind, name)`. `None` means «everything the
/// manifest declares», which is the successful path: every layer ran, so every
/// declared resource is on the machine with the spec that was asked for.
///
/// `created` is what this apply created; only those get the creation record
/// ([`super::conditions::CREATED_SPEC`]) — a resource left alone keeps the one
/// it was created with, which is what makes it worth comparing against.
fn stamp_all(
    docs: &[manifest::ManifestDoc],
    stack: &str,
    only: Option<&std::collections::BTreeSet<(String, String)>>,
    created: &std::collections::BTreeSet<(String, String)>,
) -> Result<()> {
    for d in desired_of(docs)?.0 {
        if !super::kinds::converges(&d.kind) {
            continue;
        }
        if let Some(set) = only {
            if !set.contains(&(d.kind.clone(), d.name.clone())) {
                continue;
            }
        }
        // Whether the author marked this resource protected (`delonix.io/protect`
        // annotation == "true"). It travels to each `stamp()` so the mark can be
        // persisted on the record; absent ⇒ `false` ⇒ no mark is written.
        let protected = manifest::of_kind(docs, &d.kind)
            .into_iter()
            .find(|doc| manifest::plan_name(doc) == d.name)
            .map(|doc| {
                doc.metadata
                    .annotations
                    .get(reconcile::PROTECT)
                    .map(|v| v == "true")
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let r = match d.kind.as_str() {
            k::CONTAINER => {
                let spec = created_doc(docs, created, &d.kind, &d.name)
                    .and_then(super::container::created_spec_of);
                super::container::stamp(&d.name, stack, &d.fields, spec.as_ref(), protected)
            }
            k::VOLUME => super::volume::stamp(&d.name, stack, &d.fields, protected),
            k::OBJECT_STORAGE => super::objectstorage::stamp(&d.name, stack, &d.fields, protected),
            k::NETWORK => super::network::stamp(&d.name, stack, &d.fields, protected),
            k::NETWORK_ROUTE => super::netroute::stamp(&d.name, stack, &d.fields, protected),
            k::SERVICE => super::service::stamp(&d.name, stack, &d.fields, protected),
            k::GITOPS_SOURCE => super::gitops::stamp(&d.name, stack, &d.fields, protected),
            k::PIPELINE => super::pipeline::stamp(&d.name, stack, &d.fields, protected),
            k::COMPUTE_PLACEMENT => {
                super::compute_placement::stamp(&d.name, stack, &d.fields, protected)
            }
            k::NETWORK_GATEWAY => {
                super::network_gateway::stamp(&d.name, stack, &d.fields, protected)
            }
            k::NETWORK_ZONE => super::network_zone::stamp(&d.name, stack, &d.fields, protected),
            k::SYSTEM_CONTAINER => {
                super::system_container::stamp(&d.name, stack, &d.fields, protected)
            }
            k::IPPOOL => super::ippool::stamp(&d.name, stack, &d.fields, protected),
            k::IP_ADDRESS => super::ipaddress::stamp(&d.name, stack, &d.fields, protected),
            k::SNAPSHOT => super::snapshot::stamp(&d.name, stack, &d.fields, protected),
            k::STORAGE_POOL => super::storage_pool::stamp(&d.name, stack, &d.fields, protected),
            k::HTTP_ROUTE | k::INGRESS => {
                super::httproute::stamp(&d.kind, &d.name, stack, &d.fields, protected)
            }
            k::POD => {
                let spec =
                    created_doc(docs, created, &d.kind, &d.name).map(super::pod::created_spec_of);
                super::pod::stamp(&d.name, stack, &d.fields, spec.as_ref(), protected)
            }
            k::VM => {
                let spec =
                    created_doc(docs, created, &d.kind, &d.name).map(super::vm::created_spec_of);
                super::vm::stamp(&d.name, stack, &d.fields, spec.as_ref(), protected)
            }
            k::NETWORK_ACCESS_RULE => {
                super::network_access_rule::stamp(&d.name, stack, &d.fields, protected)
            }
            // `Image` is shared content and deliberately not ownable — stamping
            // it for one stack would hand another stack's cache an owner.
            k::IMAGE => Ok(()),
            // A Secret and its cleartext sibling Config carry no owner (ADR-0090:
            // shared content is not stamped), so no stack prunes them.
            k::SECRET | k::CONFIG => Ok(()),
            // Same reasoning as `Image` — an App's output is shared content,
            // stamping it for one stack would hand another stack's cache an
            // owner.
            k::APP => Ok(()),
            _ => Ok(()),
        };
        // A stamp that fails must not fail the apply — the resource IS created
        // and working; what is lost is the ownership record. Say it loudly
        // instead, because the consequence (it will be re-adopted next run, and
        // never pruned) is invisible otherwise.
        if let Err(e) = r {
            eprintln!(
                "{}",
                super::po::tf(
                    "WARNING: {kind}/{name}: could not record stack ownership ({err}) — it \
                     will be adopted again on the next apply and `--prune` will not see it",
                    &[
                        ("kind", &d.kind),
                        ("name", &d.name),
                        ("err", &e.to_string())
                    ],
                )
            );
        }
    }
    Ok(())
}

/// `stack rollback --to N` — replay a recorded revision.
///
/// A rollback IS an apply. It loads the manifest of revision N from the record
/// and runs it through `apply_docs`, which is the same path a normal apply
/// takes — not a second one that would drift away from it. It also records a
/// revision of its own, marked with the one it replayed.
///
/// # What it does NOT put back, and why that is said out loud
///
/// «Rollback» promises more than any manifest replay can deliver, so the gap is
/// printed before anything runs rather than discovered afterwards:
///
/// - **Resources created after N stay.** The replayed manifest does not declare
///   them, and an apply never deletes what it was not asked to. `--prune` is
///   what removes them, and it is opt-in for the same reason it is opt-in on
///   `apply`.
/// - **Deleted data does not come back.** A volume dropped since N is recreated
///   EMPTY — the record holds a manifest, not the bytes. This one is not a
///   warning at all any more: it is printed FIRST, by name, and the rollback is
///   REFUSED until each resource is named back with `--accept-partial`
///   (ADR-0143 D2). A warning after a thirty-line plan is read by nobody, and a
///   rollback that exits 0 is read as «we are back».
/// - **A cold field still needs `--replace`.** Reverting an image tag destroys
///   and recreates the container, exactly as it would through `apply`, and the
///   refusal is the same one.
///
/// A FAILED revision is refused as a target. Its manifest is on record because
/// reading it after an incident is the point, but replaying a manifest that is
/// known not to have applied cleanly is not a way back to anything.
#[allow(clippy::too_many_arguments)] // each argument is one flag of `stack rollback`
fn rollback(
    to: u32,
    name: Option<String>,
    file: Option<PathBuf>,
    dry_run: bool,
    replace: Vec<String>,
    reboot: Vec<String>,
    accept_partial: Vec<String>,
    do_prune: bool,
) -> Result<()> {
    // The manifest is resolved for its DIRECTORY and its name, not its contents:
    // a replayed manifest may reference files next to it, and `base` has to keep
    // pointing there.
    let path = manifest::resolve_path(file)?;
    let stack = stack_name(&path, name.as_deref());
    let root = super::util::state_root();

    let revs = super::revision::list(&root, &stack);
    let Some(rev) = revs.iter().find(|r| r.number == to) else {
        return Err(delonix_model::Error::NotFound(super::po::tf(
            "revision {n} of stack '{stack}' (`stack history` lists them)",
            &[("n", &to.to_string()), ("stack", &stack)],
        )));
    };
    if !rev.ok {
        return Err(delonix_model::Error::Invalid(super::po::tf(
            "revision {n} of stack '{stack}' is a FAILED apply — it is on record so it can be \
             read, not replayed. Pick one that succeeded (`stack history`).",
            &[("n", &to.to_string()), ("stack", &stack)],
        )));
    }

    let yaml = super::revision::manifest_of(&root, &stack, to)?;
    let docs = manifest::load_str(
        &yaml,
        &super::po::tf(
            "revision {n} of stack '{stack}'",
            &[("n", &to.to_string()), ("stack", &stack)],
        ),
    )?;

    super::gitops::refuse_self_target(&docs, &stack, super::gitops::Applier::Operator)?;
    let changes = build_plan(&docs, &stack)?;
    // What the replay CANNOT put back, before anything else — before the header
    // and before the plan (ADR-0143 D2). A plan is thirty lines of things that
    // will work; a reader who meets the one line that will not work after them
    // has already decided. Named, resource by resource: the sentence this
    // replaces counted every `Create` and called them all EMPTY, which was
    // wrong for thirty-one of the thirty-six Kinds — a recreated `Container` is
    // rebuilt from its document — and named none of the ones where it was true.
    let lost = unrestorable(&changes);
    for (key, what) in &lost {
        super::output::warn(&super::po::tf(
            "{key} comes back WITHOUT {what} — the record holds the manifest, never the contents",
            &[("key", key), ("what", super::po::t(what))],
        ));
    }
    // And refused unless each one is named. D2: «where the engine cannot
    // restore, it refuses rather than performing a partial rollback that looks
    // complete». The refusal is the whole point — a rollback that returns 0 is
    // read as «we are back», and for these resources that reading is false.
    let unaccepted = unaccepted(&lost, &changes, &accept_partial);
    // A DRY RUN is never refused. Refusing one would make the operator
    // authorise destroying data in order to SEE what the rollback would do,
    // which is the opposite of what `--dry-run` is for — and D2 asks for the
    // irreversible part «before the plan», not instead of it. So the real run
    // stops here, and the dry run says the same thing after the plan it came
    // for.
    if !unaccepted.is_empty() && !dry_run {
        for (key, what) in &unaccepted {
            eprintln!("  ✗ {}", accept_hint(key, what));
        }
        return Err(delonix_model::Error::Invalid(super::po::tf(
            "stack rollback refused: {n} resource(s) cannot be restored, only recreated (nothing was changed)",
            &[("n", &unaccepted.len().to_string())],
        )));
    }
    println!(
        "{}",
        super::po::tf(
            "Rollback of stack \"{stack}\" to revision {n} ({when})",
            &[
                ("stack", &stack),
                ("n", &to.to_string()),
                ("when", &delonix_node::fmt_local_ts(rev.ts)),
            ],
        )
    );
    // The same renderer `stack plan` uses. A rollback that printed its own
    // shape would be a second way to describe the same decision, and the two
    // would drift — the failure this file already carries three lessons about.
    render_plan(&path, &stack, &mark_unpruned(changes.clone(), do_prune));

    // What the replay leaves standing. Counted from the plan, so the number is
    // this rollback's and not a general disclaimer.
    let to_delete = changes
        .iter()
        .filter(|c| c.action == Action::Delete)
        .count();
    if to_delete > 0 && !do_prune {
        super::output::warn(&super::po::tf(
            "{n} resource(s) exist that revision {rev} does not declare. A rollback does not \
             delete on its own — pass `--prune` to remove them.",
            &[("n", &to_delete.to_string()), ("rev", &to.to_string())],
        ));
    }
    if dry_run {
        for (key, what) in &unaccepted {
            super::output::warn(&accept_hint(key, what));
        }
        return Ok(());
    }
    apply_docs(
        &docs,
        &path,
        Some(&stack),
        replace,
        reboot,
        do_prune,
        Some(to),
        super::gitops::Applier::Operator,
        None,
    )
}

/// The one sentence that names the resource and the flag, written once because
/// the refusal and the dry run must not drift into two descriptions of the same
/// decision — the mistake this file already carries three lessons about.
fn accept_hint(key: &str, what: &'static str) -> String {
    super::po::tf(
        "{key}: pass `--accept-partial {key}` to roll back without {what}",
        &[("key", key), ("what", super::po::t(what))],
    )
}

/// `stack history` — what this stack applied, and when.
///
/// Reads the record and nothing else. Deliberately does NOT probe the machine:
/// «what was applied» and «what is there now» are different questions, and
/// `stack ls`/`plan` already answer the second. Mixing them here would invite
/// exactly the reading this design refuses — treating the history as a statement
/// about what exists.
fn history(
    name: Option<String>,
    file: Option<PathBuf>,
    show: Option<u32>,
    output: super::output::OutputFormat,
) -> Result<()> {
    let output = super::config::resolve_output(&super::util::state_root(), output);
    // The manifest is read for its NAME, not its contents — a stack whose file
    // has since been deleted still has a history, so a missing file is only an
    // error when no `--name` was given to stand in for it.
    let stack = match (&name, manifest::resolve_path(file)) {
        (Some(n), _) => n.clone(),
        (None, Ok(p)) => stack_name(&p, None),
        (None, Err(e)) => return Err(e),
    };
    let root = super::util::state_root();

    if let Some(n) = show {
        print!("{}", super::revision::manifest_of(&root, &stack, n)?);
        return Ok(());
    }

    let revs = super::revision::list(&root, &stack);
    if matches!(output, super::output::OutputFormat::Json) {
        println!("{}", serde_json::to_string_pretty(&revs)?);
        return Ok(());
    }
    if revs.is_empty() {
        // Not an error, and it says which stack it looked for: the commonest
        // cause is a name that does not match, not an absent history.
        println!(
            "{}",
            super::po::tf(
                "no revisions recorded for stack '{stack}' — one is written per `stack apply` that asks for a change, or fails",
                &[("stack", &stack)],
            )
        );
        return Ok(());
    }
    // COMMIT is ADR-0137 D4 guard 3, which wants «what is live, and from which
    // commit» answerable from the node alone. A hand-run apply has none and
    // prints `-`; the digests that commit carried come out whole under
    // `-o json`, because one more column of 71-character references would wreck
    // the table the way a registry error does.
    let mut t =
        super::output::Table::new(&["REV", "WHEN", "RESULT", "COMMIT", "MANIFEST", "CHANGES"]);
    for r in revs.iter().rev() {
        let changes = if r.summary.is_empty() {
            "-".to_string()
        } else {
            r.summary
                .iter()
                .filter(|(_, n)| **n > 0)
                .map(|(k, n)| format!("{n} {k}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        // The reason is shown on the RESULT column rather than hidden behind
        // another command: a failed revision with no reason next to it sends the
        // reader looking somewhere else for the one thing they came for.
        //
        // TRUNCATED here, and only here. Measured live: a registry error is ~200
        // characters with a `hint:` glued on, the column widens to fit it, and
        // every other column is pushed off the terminal — the table stops being
        // a table to carry one cell. The full text stays in the record and comes
        // out whole under `-o json`, which is where a reader who wants all of it
        // is already going.
        let result = if r.ok {
            // A rollback IS an apply, so without saying so the history shows two
            // entries that look alike with no way to tell the second was a
            // deliberate step backwards. That is the whole reason the field
            // exists, and not printing it would have made it decorative.
            match r.rollback_of {
                Some(n) => super::po::tf("ok (rollback of {n})", &[("n", &n.to_string())]),
                None => "ok".to_string(),
            }
        } else {
            match &r.error {
                Some(e) => {
                    let short: String = e.chars().take(48).collect();
                    if e.chars().count() > 48 {
                        format!("failed: {short}…")
                    } else {
                        format!("failed: {short}")
                    }
                }
                None => "failed".to_string(),
            }
        };
        // The attested count rides the COMMIT cell rather than taking a column
        // of its own: it is only ever asked about alongside the commit, and an
        // apply with no pinned digest says nothing instead of «0 of 0».
        let commit = match &r.commit {
            Some(c) => {
                let short: String = c.chars().take(12).collect();
                let pinned = r.images.len();
                if pinned == 0 {
                    short
                } else {
                    let ok = r.images.iter().filter(|a| a.attested()).count();
                    format!("{short} ({ok}/{pinned})")
                }
            }
            None => "-".to_string(),
        };
        t.row(vec![
            r.number.to_string(),
            delonix_node::fmt_local_ts(r.ts),
            result,
            commit,
            r.manifest.clone(),
            changes,
        ]);
    }
    t.print();
    Ok(())
}

/// `stack validate` — dry-run: only runs `validate_graph` and reports, without applying.
fn validate(file: Option<PathBuf>, strict: bool) -> Result<()> {
    validate_as("stack validate", file, strict)
}

/// The same, told which command the user actually typed.
///
/// `manifest validate` is this function under another name, and it printed
/// «stack validate: OK». A verdict that names a command the user did not run
/// sends them to the wrong page of the manual, and makes a transcript say the
/// wrong thing about what was checked.
pub(crate) fn validate_as(cmd: &str, file: Option<PathBuf>, strict: bool) -> Result<()> {
    let path = manifest::resolve_path(file)?;
    let docs = manifest::load_lenient(&path)?;
    let (mut issues, advisories) = validate_graph_both(&docs);
    for a in &advisories {
        println!("  ⚠ {a}");
    }
    // A source whose passes apply into the stack this manifest would be
    // applied as: the apply refuses it, so validation does too.
    let self_targets = super::gitops::self_target_problems(&docs, &stack_name(&path, None));
    let self_target_count = self_targets.len();
    issues.extend(self_targets);
    // The spec validators `plan` and `apply` run. Before this, `validate` said
    // OK to a spec `plan` refuses — see `spec_problem_of`.
    issues.extend(docs.iter().filter_map(spec_problem_of));
    // Fields the load has just warned about. Saying `OK` on the line after
    // `unknown field 'resources.ram' — ignored` was the engine contradicting
    // itself inside two lines: the reference graph WAS fine, and the manifest
    // still did not mean what it says. The count makes the verdict match what
    // was printed; `--strict` turns it into an exit code for a pipeline.
    let ignored = manifest::unknown_field_warnings();
    if issues.is_empty() {
        if ignored == 0 {
            println!(
                "{}",
                super::po::tf(
                    "{cmd}: OK — {n} document(s), all references resolved",
                    &[("cmd", cmd), ("n", &docs.len().to_string())],
                )
            );
            super::plugin::note_not_applied(&docs);
            return Ok(());
        }
        println!(
            "{}",
            super::po::tf(
                "{cmd}: {n} document(s), all references resolved — but {w} field(s) are not understood (see the warnings above)",
                &[
                    ("cmd", cmd),
                    ("n", &docs.len().to_string()),
                    ("w", &ignored.to_string()),
                ],
            )
        );
        // What `plan` and `apply` do with the same file, under the same switch (#1799).
        if strict || !manifest::manifest_lenient() {
            return Err(delonix_model::Error::Invalid(super::po::tf(
                "{w} field(s) not understood — `apply` refuses this manifest \
                 (DELONIX_MANIFEST_LENIENT=1 accepts it, `--strict` never does)",
                &[("w", &ignored.to_string())],
            )));
        }
        Ok(())
    } else {
        for i in &issues {
            println!("  ✗ {i}");
        }
        Err(delonix_model::Error::Invalid(issues_summary(
            issues.len(),
            shape_issue_count(&docs),
            spec_issue_count(&docs) + self_target_count,
            name_issue_count(&docs),
            unreadable_spec_count(&docs),
        )))
    }
}

/// How many of the validation issues are VM shapes (a ceiling of 0, or
/// below the boot size) rather than references.
pub(crate) fn shape_issue_count(docs: &[manifest::ManifestDoc]) -> usize {
    docs.iter()
        .filter(|d| d.kind == k::VM)
        .filter(|d| super::vm::shape_problem(d).is_some())
        .count()
}

/// How many of the validation issues are pull-source specs the apply would
/// refuse.
pub(crate) fn spec_issue_count(docs: &[manifest::ManifestDoc]) -> usize {
    docs.iter()
        .filter(|d| d.kind == k::GITOPS_SOURCE)
        .filter(|d| super::gitops::spec_problem(d).is_some())
        .count()
}

/// The per-Kind spec validators that `plan` and `apply` run, applied to one
/// document.
///
/// `validate` used to run the reference graph plus exactly two narrow probes —
/// a VM's `shape_problem` and a `GitOpsSource`'s `spec_problem` — and none of
/// the validators that decide whether the spec itself is readable. The result,
/// measured: `restartPolicy: alway` on a `kind: VirtualMachine` and on a
/// `kind: Container`, and `extraNics: [{ type: brige }]` on a VM, all printed
/// `stack validate: OK` and then `stack plan` refused every one of them with
/// `DX-1000`.
///
/// That is the wrong way round for the command a pipeline runs as its gate.
/// `--strict` exists on this subcommand «for CI», and the help calls it a
/// dry-run of the manifest; a dry-run that green-ticks what the next step
/// refuses is not a safety net, it is a second opinion nobody asked for.
///
/// Calling the SAME functions rather than re-deriving the rules is the point:
/// a second list of what a spec may hold is the thing that drifts, and the
/// refusals these carry (ADR-0007's published sets, the `credentials` block,
/// the restart policy) were each written once, at the chokepoint `plan` and
/// `apply` already share.
///
/// Nothing here touches a store or a node: every one of these takes a document
/// and returns a spec, so `validate` stays the command that touches nothing.
fn spec_problem_of(doc: &manifest::ManifestDoc) -> Option<String> {
    let e = match doc.kind.as_str() {
        k::VM => super::vm::vm_spec_of(doc).err(),
        k::CONTAINER => super::container::container_spec_of(doc).err(),
        k::POD => return super::pod::spec_problem(doc),
        k::HTTP_ROUTE | k::INGRESS => return super::httproute::spec_problem(doc),
        k::STORAGE_POOL => super::storage_pool::spec_of(doc).err(),
        k::PIPELINE => return super::pipeline::spec_problem(doc),
        // The second half of the same gap, measured on `54f78a81c` after the
        // first half shipped: a `Bucket` with an unknown `backend`, a
        // `RuntimePolicy` with a `mode` that is neither of the two, and a
        // `ComputePlacement` with a continent outside the seven codes or an
        // empty `destinations`, each answered `stack validate: OK` rc 0 and was
        // refused by `stack plan` rc 1. The first slice wired the Kinds whose
        // refusal comes from deserializing the spec; these three refuse by NAME,
        // inside their own validator, which is why they survived it.
        k::OBJECT_STORAGE => return super::objectstorage::spec_problem(doc),
        k::RUNTIME_POLICY => return super::policy::spec_problem(doc),
        k::COMPUTE_PLACEMENT => return super::compute_placement::spec_problem(doc),
        // `GitOpsSource` is already covered, by `spec_problem`, and counted
        // separately in the summary line. Listing it here too would report one
        // problem twice.
        _ => None,
    }?;
    Some(e.to_string())
}

/// How many of the validation issues are specs the apply would refuse.
pub(crate) fn unreadable_spec_count(docs: &[manifest::ManifestDoc]) -> usize {
    docs.iter().filter(|d| spec_problem_of(d).is_some()).count()
}

/// How many of the validation issues are container names `run` would refuse.
pub(crate) fn name_issue_count(docs: &[manifest::ManifestDoc]) -> usize {
    docs.iter()
        .filter(|d| d.kind == k::CONTAINER)
        .filter(|d| super::container::name_problem(d).is_some())
        .count()
}

/// The count line under a failed validation, naming each kind of problem by
/// what it is: a shape, a spec or a name problem is not an «unresolved
/// reference». Pure.
pub(crate) fn issues_summary(
    total: usize,
    shapes: usize,
    specs: usize,
    names: usize,
    unreadable: usize,
) -> String {
    let refs = total.saturating_sub(shapes + specs + names + unreadable);
    let mut parts = Vec::new();
    if refs > 0 {
        parts.push(super::po::tf(
            "{n} unresolved reference(s)",
            &[("n", &refs.to_string())],
        ));
    }
    if shapes > 0 {
        parts.push(super::po::tf(
            "{n} invalid VM shape(s)",
            &[("n", &shapes.to_string())],
        ));
    }
    if specs > 0 {
        parts.push(super::po::tf(
            "{n} invalid GitOpsSource spec(s)",
            &[("n", &specs.to_string())],
        ));
    }
    if names > 0 {
        parts.push(super::po::tf(
            "{n} invalid container name(s)",
            &[("n", &names.to_string())],
        ));
    }
    if unreadable > 0 {
        parts.push(super::po::tf(
            "{n} spec(s) the apply would refuse",
            &[("n", &unreadable.to_string())],
        ));
    }
    parts.join("; ")
}

/// Built-in network names (not references to a `kind: Network`): containers
/// have `host`/`none`; VMs have the field's own default (`ingress`, always
/// there) and `bridge`, the default of older records. A container does NOT take
/// `ingress` by name: `container run --network ingress` answers DX-4000.
fn is_builtin_net(net: &str, is_vm: bool) -> bool {
    matches!(net, "" | "host" | "none")
        || (is_vm && (net == "bridge" || net == super::vm::default_network()))
}

/// Extracts the named VOLUME names from a `spec.volumes` (`["data:/x", ...]`).
/// Bind mounts (`/host:/x`) and empty entries are not references to resources.
fn volume_refs(doc: &manifest::ManifestDoc) -> Vec<String> {
    let Some(seq) = doc.spec.get("volumes").and_then(|v| v.as_sequence()) else {
        return Vec::new();
    };
    seq.iter()
        .filter_map(|v| v.as_str())
        .filter_map(|s| {
            let name = s.split(':').next().unwrap_or("");
            // Mirrors `delonix_volume::VolumeStore::resolve_spec_in`'s own
            // `named` test EXACTLY (`/host:...` AND `./relative:...` are both
            // bind mounts, not named-volume references) — a validator that
            // only excluded the `/`-prefixed form flagged every relative bind
            // mount (`./addons:/mnt/extra-addons`) as an undeclared volume,
            // even though `stack apply` resolves and mounts it correctly.
            if name.is_empty() || name.starts_with('/') || name.starts_with('.') {
                None // bind mount or junk — not a named volume
            } else {
                Some(name.to_string())
            }
        })
        .collect()
}

/// A workload (`Container` or `VirtualMachine`) ALREADY on the machine, carried
/// into the reference graph with the two things a bare name cannot tell apart:
/// the `namespace` it lives in — so a bare reference matching the same name in
/// two namespaces is the `AmbiguousContainer` `Store::load` raises, caught at
/// `validate` instead of halfway through an `apply` — and its `labels`, so a
/// `Service` selector is matched against what actually RUNS, not only against
/// what the manifest declares.
#[derive(Clone)]
pub(crate) struct ExistingWorkload {
    pub name: String,
    pub namespace: String,
    pub labels: std::collections::BTreeMap<String, String>,
}

/// The problems only (empty = intact graph), for a caller that has nothing to do
/// with an advisory. See [`validate_graph_both`].
pub(crate) fn validate_graph(docs: &[manifest::ManifestDoc]) -> Vec<String> {
    validate_graph_both(docs).0
}

/// Resolves all the manifest cross-references against what it DECLARES plus
/// what already EXISTS in the stores (read, best-effort). Returns
/// `(problems, advisories)`: a problem stops the apply before the first
/// creation, an advisory is printed and the apply goes on. **Touches nothing** —
/// it is the base shared by `stack validate` (dry-run) and by the `apply` gate.
pub(crate) fn validate_graph_both(docs: &[manifest::ManifestDoc]) -> (Vec<String>, Vec<String>) {
    let root = super::util::state_root();

    // Resources already present on the machine count as resolved (a manifest may
    // reference a network created in a previous apply). Best-effort: if a store does
    // not open, we proceed with only what the manifest declares.
    let existing_networks: Vec<String> = delonix_sdn::NetworkStore::open(&root)
        .and_then(|s| s.list())
        .map(|ns| ns.into_iter().map(|n| n.name).collect())
        .unwrap_or_default();
    let existing_volumes: Vec<String> = delonix_volume::VolumeStore::open(&root)
        .and_then(|s| s.list())
        .map(|vs| vs.into_iter().map(|v| v.name).collect())
        .unwrap_or_default();
    // Containers (one flat store) and VMs (per-namespace subtrees), each carried
    // with its namespace and labels — the two things a bare name cannot tell
    // apart (see [`ExistingWorkload`]). Best-effort: a store that does not open
    // contributes nothing.
    let mut existing_workloads: Vec<ExistingWorkload> = super::util::open_stores_read()
        .and_then(|(_, cstore)| Ok(cstore.list()?))
        .map(|cs| {
            cs.into_iter()
                .map(|c| ExistingWorkload {
                    name: c.name,
                    namespace: c.namespace,
                    labels: c.labels,
                })
                .collect()
        })
        .unwrap_or_default();
    existing_workloads.extend(
        delonix_vm::list(&root)
            .unwrap_or_default()
            .into_iter()
            .map(|v| ExistingWorkload {
                name: v.name,
                namespace: v.namespace,
                labels: v.labels,
            }),
    );
    let existing_secrets: Vec<String> = delonix_state::SecretStore::open(&root)
        .map(|s| s.list().into_iter().map(|sec| sec.name).collect())
        .unwrap_or_default();
    let existing_configs: Vec<String> = delonix_state::ConfigStore::open_existing(&root)
        .ok()
        .flatten()
        .map(|c| c.list().into_iter().map(|cfg| cfg.name).collect())
        .unwrap_or_default();

    validate_graph_full(
        docs,
        &existing_networks,
        &existing_volumes,
        &existing_workloads,
        &existing_secrets,
        &existing_configs,
        &super::system_container::registered_names(),
    )
}

/// The name a Pod document is WRITTEN under: an instance of a Pod with
/// `replicas` carries its parent's name in an annotation.
pub(crate) fn written_pod_name(doc: &manifest::ManifestDoc) -> &str {
    doc.metadata
        .annotations
        .get(super::application::REPLICA_OF)
        .map_or(doc.metadata.name.as_str(), String::as_str)
}

/// Each Pod's `dependsOn` pod names, by written name (instances folded into
/// their Pod). A spec that does not parse contributes nothing here: the Pod's
/// own validation names that.
pub(crate) fn pod_dependencies(
    docs: &[manifest::ManifestDoc],
) -> std::collections::BTreeMap<String, Vec<delonix_compute::pod::PodDependency>> {
    let mut out = std::collections::BTreeMap::new();
    for d in docs.iter().filter(|d| d.kind == k::POD) {
        let deps: Vec<delonix_compute::pod::PodDependency> = d
            .spec
            .get("dependsOn")
            .and_then(|v| serde_yaml::from_value(v.clone()).ok())
            .unwrap_or_default();
        out.entry(written_pod_name(d).to_string()).or_insert(deps);
    }
    out
}

/// `dependsOn` problems: a Pod the manifest does not declare, a Pod that
/// waits for itself, and a cycle (named as the path that closes it).
fn pod_dependency_problems(docs: &[manifest::ManifestDoc]) -> Vec<String> {
    let graph = pod_dependencies(docs);
    let mut out = Vec::new();
    for (pod, deps) in &graph {
        for d in deps {
            if d.pod == *pod {
                out.push(super::po::tf(
                    "Pod '{name}' → dependsOn names the Pod itself",
                    &[("name", pod)],
                ));
            } else if !graph.contains_key(&d.pod) {
                out.push(super::po::tf(
                    "Pod '{name}' → dependsOn '{dep}' is not a Pod of this manifest",
                    &[("name", pod), ("dep", &d.pod)],
                ));
            }
        }
    }
    if let Some(cycle) = pod_dependency_cycle(&graph) {
        out.push(super::po::tf(
            "Pod dependsOn: a cycle prevents ordering the apply: {path}",
            &[("path", &cycle.join(" -> "))],
        ));
    }
    out
}

/// The first `dependsOn` cycle found, as `a -> b -> a`. Self-references are
/// reported on their own and skipped here.
fn pod_dependency_cycle(
    graph: &std::collections::BTreeMap<String, Vec<delonix_compute::pod::PodDependency>>,
) -> Option<Vec<String>> {
    fn visit(
        n: &str,
        graph: &std::collections::BTreeMap<String, Vec<delonix_compute::pod::PodDependency>>,
        state: &mut std::collections::BTreeMap<String, u8>,
        path: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        match state.get(n) {
            Some(2) => return None,
            Some(1) => {
                let from = path.iter().position(|p| p == n).unwrap_or(0);
                let mut c = path[from..].to_vec();
                c.push(n.to_string());
                return Some(c);
            }
            _ => {}
        }
        state.insert(n.to_string(), 1);
        path.push(n.to_string());
        for d in graph.get(n).into_iter().flatten() {
            if d.pod != n && graph.contains_key(&d.pod) {
                if let Some(c) = visit(&d.pod, graph, state, path) {
                    return Some(c);
                }
            }
        }
        path.pop();
        state.insert(n.to_string(), 2);
        None
    }
    let mut state = std::collections::BTreeMap::new();
    for n in graph.keys() {
        if let Some(c) = visit(n, graph, &mut state, &mut Vec::new()) {
            return Some(c);
        }
    }
    None
}

/// Waits until every instance of the Pod written as `pod` meets `cond`, or
/// the rollout deadline passes. Used by the Pod apply before it creates a Pod
/// that `dependsOn` this one.
pub(crate) fn wait_pod_condition(
    docs: &[manifest::ManifestDoc],
    pod: &str,
    cond: delonix_compute::pod::PodCondition,
) -> std::result::Result<(), String> {
    use delonix_model::records::Status;
    let instances: Vec<String> = docs
        .iter()
        .filter(|d| d.kind == k::POD && written_pod_name(d) == pod)
        .map(|d| d.metadata.name.clone())
        .collect();
    let start = std::time::Instant::now();
    loop {
        let containers = super::util::open_stores()
            .ok()
            .and_then(|(_, s)| s.list().ok())
            .unwrap_or_default();
        let met = |inst: &String| -> bool {
            let members: Vec<&delonix_compute::Container> = containers
                .iter()
                .filter(|c| c.labels.get(super::pod::POD_LABEL) == Some(inst))
                .filter(|c| !c.labels.contains_key(delonix_compute::pod::POD_INIT_LABEL))
                .collect();
            if members.is_empty() {
                return false;
            }
            let reconciled: Vec<delonix_compute::Container> = members
                .iter()
                .map(|c| {
                    let mut c = (*c).clone();
                    delonix_linux::reconcile_status(&mut c);
                    c
                })
                .collect();
            let statuses: Vec<String> = reconciled.iter().map(reported_status).collect();
            let runs: Vec<Status> = reconciled.iter().map(|c| c.status.clone()).collect();
            pod_condition_met(cond, &statuses, &runs)
        };
        let pending = instances.iter().find(|i| !met(i));
        match pending {
            None => return Ok(()),
            Some(n) if start.elapsed() >= ROLLOUT_DEADLINE => return Err(n.clone()),
            Some(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
        }
    }
}

/// Whether the members of one Pod instance meet a `dependsOn` condition. PURE:
/// `statuses` are the reported statuses (`healthy`, `starting`, `running`, …),
/// `runs` the reconciled run states, member for member.
pub(crate) fn pod_condition_met(
    cond: delonix_compute::pod::PodCondition,
    statuses: &[String],
    runs: &[delonix_model::records::Status],
) -> bool {
    use delonix_compute::pod::PodCondition;
    use delonix_model::records::Status;
    if runs.is_empty() {
        return false;
    }
    match cond {
        PodCondition::Ready => statuses.iter().all(|s| ready_status(k::CONTAINER, s)),
        PodCondition::Started => runs.iter().all(|r| {
            matches!(
                r,
                Status::Running | Status::Paused | Status::Stopped | Status::Failed(_)
            )
        }),
        PodCondition::Completed => runs.iter().all(|r| matches!(r, Status::Stopped)),
    }
}

/// Why a container-scope policy cannot target `target`, when it names a VM
/// declared in the same manifest (and no Container of that name).
fn container_scope_target_problem(
    kind: &str,
    name: &str,
    target: &str,
    plain: &std::collections::HashSet<String>,
    vms: &std::collections::HashSet<String>,
) -> Option<String> {
    if plain.contains(target) {
        return None;
    }
    if vms.contains(target) {
        return Some(super::po::tf(
            "{kind} '{name}' → target '{target}' is a VirtualMachine — use `scope: vm`, which puts the policy on the provider's firewall",
            &[("kind", kind), ("name", name), ("target", target)],
        ));
    }
    None
}

/// PURE core of `validate_graph`: receives what already exists on the machine as
/// explicit lists (instead of reading the stores), so the tests are
/// deterministic and do not depend on the real state of the dev machine.
#[cfg(test)]
fn validate_graph_with(
    docs: &[manifest::ManifestDoc],
    existing_networks: &[String],
    existing_volumes: &[String],
    existing_containers: &[String],
    existing_secrets: &[String],
) -> Vec<String> {
    // A bare name on the machine, with no namespace or labels stated, is one in
    // the `default` namespace — exactly what these containment-only tests meant
    // before the graph learned about namespaces.
    let existing_workloads: Vec<ExistingWorkload> = existing_containers
        .iter()
        .map(|n| ExistingWorkload {
            name: n.clone(),
            namespace: "default".to_string(),
            labels: Default::default(),
        })
        .collect();
    validate_graph_full(
        docs,
        existing_networks,
        existing_volumes,
        &existing_workloads,
        existing_secrets,
        &[],
        &[],
    )
    .0
}

/// [`validate_graph_with`] with the registered system containers too: the
/// targets a `scope: systemcontainer` policy may name.
fn validate_graph_full(
    docs: &[manifest::ManifestDoc],
    existing_networks: &[String],
    existing_volumes: &[String],
    existing_workloads: &[ExistingWorkload],
    existing_secrets: &[String],
    existing_configs: &[String],
    existing_system_containers: &[String],
) -> (Vec<String>, Vec<String>) {
    use std::collections::HashSet;

    let declared = |kinds: &[&str]| -> HashSet<String> {
        docs.iter()
            .filter(|d| kinds.contains(&d.kind.as_str()))
            .map(|d| d.metadata.name.clone())
            .collect()
    };
    let mut networks = declared(&[k::NETWORK]);
    let mut volumes = declared(&[k::VOLUME, k::STORAGE]);
    // A Pod is a workload target like any other, and leaving it out made the
    // RECOMMENDED spelling unusable: with `Container` on sunset, a manifest that
    // follows the advice and writes `kind: Pod` had every `Dependency`,
    // `NetworkPolicy` and `HTTPRoute` reference to it rejected as «not a
    // declared or existing Container». Found by converting the published
    // examples, not by reading — the reference check only ever saw one Kind
    // because, when it was written, one Kind was all there was.
    //
    // A Pod's members are named `<pod>-cN` unless the member names itself, but
    // the reference is to the POD: that is the name the netns, the address and
    // the firewall chain all hang off.
    // A VM is a workload target too: a route published by `VirtualMachine.spec.expose`
    // names it as its backend (ADR-0046), and `Dependency` documents already say
    // «containers/VMs». These three Kinds are the `workload_kinds` the reference
    // resolver below treats as the targets a bare/qualified name may point at.
    //
    // What a container-scope policy CANNOT govern, declared in this very manifest:
    // a VM (its firewall is the provider's, `scope: vm`). It used to pass this
    // check and fail at apply with «no such container», after the layers before
    // the policy had already created things. A Pod IS governable: it is one
    // target, with the shared netns for identity (`pod::pod_view`).
    let plain_containers = declared(&[k::CONTAINER]);
    let declared_vms = declared(&[k::VM]);
    let mut secrets = declared(&[k::SECRET]);
    let mut configs = declared(&[k::CONFIG]);
    let mut system_containers = declared(&[k::SYSTEM_CONTAINER]);
    system_containers.extend(existing_system_containers.iter().cloned());
    networks.extend(existing_networks.iter().cloned());
    volumes.extend(existing_volumes.iter().cloned());
    secrets.extend(existing_secrets.iter().cloned());
    configs.extend(existing_configs.iter().cloned());

    // Known keys of each Secret DECLARED inline (stringData). `None` = the
    // keys are not knowable at validation time (it uses `fromEnvFile`, whose file
    // is not read here) — in that case no key presence is validated
    // (never a false positive). Only for `Storage.passwordSecret`, which reads the
    // specific `password` key.
    let mut declared_secret_keys: std::collections::HashMap<String, Option<HashSet<String>>> =
        std::collections::HashMap::new();
    for doc in docs.iter().filter(|d| d.kind == k::SECRET) {
        let has_env_file = doc.spec.get("fromEnvFile").is_some_and(|v| !v.is_null());
        let keys = if has_env_file {
            None
        } else {
            doc.spec
                .get("stringData")
                .and_then(|v| v.as_mapping())
                .map(|m| {
                    m.keys()
                        .filter_map(|k| k.as_str())
                        .map(str::to_string)
                        .collect()
                })
        };
        declared_secret_keys.insert(doc.metadata.name.clone(), keys);
    }

    // Resolves a workload reference (`target`, `backend.service`, a Dependency's
    // `from`/`to`) the way `apply` does through `Store::load`
    // (crates/adapters/delonix-state/src/store.rs): a QUALIFIED `<namespace>/<name>`
    // matches that exact pair, a bare name matches by name. The graph used to test
    // `containers.contains(reference)` with bare names only, so a `target:
    // prod/web` — which `apply` resolves fine — was refused as «not a declared or
    // existing Container». That is `validate` refusing what `apply` accepts, the
    // dishonest-validation class this module already fights.
    //
    // `declared_scoped` carries the `<namespace>/<name>` identity of every declared
    // workload (default elided by `scoped_plan_name`, as everywhere else), so a
    // qualified reference resolves iff the namespace actually matches.
    let workload_kinds = |kind: &str| matches!(kind, k::CONTAINER | k::POD | k::VM);
    let declared_scoped: HashSet<String> = docs
        .iter()
        .filter(|d| workload_kinds(d.kind.as_str()))
        .map(|d| {
            manifest::scoped_plan_name(
                d.metadata.namespace.as_deref().unwrap_or("default"),
                &d.metadata.name,
            )
        })
        .collect();
    let declared_bare: HashSet<String> = docs
        .iter()
        .filter(|d| workload_kinds(d.kind.as_str()))
        .map(|d| d.metadata.name.clone())
        .collect();
    // The on-machine workloads, indexed for the two checks a bare name cannot do
    // on its own now that the namespace is known:
    //   * `existing_scoped` — the exact `<namespace>/<name>` pairs, so a qualified
    //     reference resolves iff that PRECISE pair runs (no longer the old lenient
    //     "any namespace" match: `apply`'s qualified `Store::load` requires the
    //     exact namespace, so this is what keeps `validate` honest with it).
    //   * `existing_ns_by_base` — base name → the namespaces that carry it. More
    //     than one is the `AmbiguousContainer` a bare `Store::load` raises, so the
    //     bare reference is refused here, naming the candidates to qualify with.
    let mut existing_scoped: HashSet<String> = HashSet::new();
    let mut existing_ns_by_base: std::collections::HashMap<
        String,
        std::collections::BTreeSet<String>,
    > = std::collections::HashMap::new();
    for w in existing_workloads {
        existing_scoped.insert(manifest::scoped_plan_name(&w.namespace, &w.name));
        existing_ns_by_base
            .entry(w.name.clone())
            .or_default()
            .insert(w.namespace.clone());
    }

    // The three outcomes a reference can have, so a bare name resolving against
    // two namespaces is reported as the ambiguity it is, not silently as resolved.
    enum Resolution {
        Resolved,
        NotFound,
        /// Candidate `<namespace>/<name>` to qualify with, sorted.
        Ambiguous(Vec<String>),
    }
    let resolve_ref = |reference: &str| -> Resolution {
        match reference.split_once('/') {
            Some((ns, base)) => {
                // Qualified: resolves iff declared OR existing with EXACTLY this
                // (namespace, name). A name only in ANOTHER namespace is the
                // `NotFound` a qualified `Store::load` returns; a qualified name
                // is never ambiguous — it already states its namespace.
                let scoped = manifest::scoped_plan_name(ns, base);
                if declared_scoped.contains(&scoped) || existing_scoped.contains(&scoped) {
                    Resolution::Resolved
                } else {
                    Resolution::NotFound
                }
            }
            None => {
                // Bare: a DECLARED workload resolves (unchanged — declared-homonym
                // ambiguity belongs to the dedup, not here; see the session's
                // out-of-scope). For a name only on the machine, more than one
                // namespace is what `Store::load` refuses as `AmbiguousContainer`.
                if declared_bare.contains(reference) {
                    Resolution::Resolved
                } else {
                    match existing_ns_by_base.get(reference) {
                        None => Resolution::NotFound,
                        Some(nss) if nss.len() <= 1 => Resolution::Resolved,
                        Some(nss) => Resolution::Ambiguous(
                            nss.iter().map(|ns| format!("{ns}/{reference}")).collect(),
                        ),
                    }
                }
            }
        }
    };
    // The one message every ambiguous bare reference gets, whatever Kind names it.
    let ambiguity_issue = |kind: &str, name: &str, reference: &str, cands: &[String]| -> String {
        super::po::tf(
            "{kind} '{name}' → '{reference}' is ambiguous: workloads named '{reference}' exist in more than one namespace ({cands}) — qualify it as <namespace>/{reference}",
            &[
                ("kind", kind),
                ("name", name),
                ("reference", reference),
                ("cands", &cands.join(", ")),
            ],
        )
    };

    let mut issues = Vec::new();
    // Findings the operator should SEE without the apply being refused.
    // `issues` stop everything before the first creation; these do not.
    let mut advisories: Vec<String> = Vec::new();
    // ADR-0127: a Pod's `dependsOn` names Pods of this manifest, and the
    // order they make has no cycle — the apply would otherwise wait forever.
    issues.extend(pod_dependency_problems(docs));

    // A route names TWO networks, and naming one that does not exist is the
    // same mistake `vm init` used to make: a manifest that refuses itself. Both
    // ends are checked, and the message says WHICH of them is missing.
    for doc in docs.iter().filter(|d| d.kind == k::NETWORK_ROUTE) {
        if let Ok(spec) = manifest::spec_of::<super::netroute::NetworkRouteSpec>(doc) {
            for (side, net) in [("from", &spec.from), ("to", &spec.to)] {
                if !networks.contains(net) {
                    issues.push(super::po::tf(
                        "NetworkRoute '{name}' → {side} network '{net}' is not declared nor does it exist",
                        &[
                            ("name", &doc.metadata.name),
                            ("side", side),
                            ("net", net),
                        ],
                    ));
                }
            }
        }
    }

    // Two documents for the SAME ordered pair, under different names.
    //
    // The duplicate check below is keyed on `(kind, metadata.name)`, and a route's
    // identity is not its document name but the pair (see `netroute::route_name`)
    // — so two differently-named documents for `web -> db` slip past it and
    // produce TWO plan lines for ONE nft element. Same class the `FirewallPolicy`
    // already refuses for one target and direction, and refused rather than
    // merged for the same reason: this is two answers to one question.
    let mut pares: HashSet<(String, String)> = HashSet::new();
    for doc in docs.iter().filter(|d| d.kind == k::NETWORK_ROUTE) {
        if let Ok(spec) = manifest::spec_of::<super::netroute::NetworkRouteSpec>(doc) {
            if !pares.insert((spec.from.clone(), spec.to.clone())) {
                issues.push(super::po::tf(
                    "NetworkRoute '{name}': the path {from} -> {to} is declared by more than one \
                     document — a route is identified by its pair, not by its name",
                    &[
                        ("name", &doc.metadata.name),
                        ("from", &spec.from),
                        ("to", &spec.to),
                    ],
                ));
            }
        }
    }

    // Duplicates within the manifest (same Kind + name) — the `apply` would create one
    // and skip the other; better to warn than to blindly apply one of the two.
    //
    // The NAMESPACE is part of the key for the Kinds where it identifies the
    // resource, and a volume with a `share:` block is one: two tenants each
    // having a `db` is the isolation the feature exists for, they get separate
    // directories, and the reconciler already tells them apart (`Volume/teamA/db`).
    // Refusing them here would make the merge of `kind: ShareVolume` a regression
    // — the very thing that used to work would stop applying.
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    for doc in docs {
        let scoped = doc.kind == k::VOLUME && doc.spec.get("share").is_some();
        let ns = match scoped {
            true => doc.metadata.namespace.clone().unwrap_or_default(),
            // Everything else keeps ONE key space, exactly as before: a plain
            // volume is global, so two of the same name are two writers of one
            // record whichever namespaces they claim.
            false => String::new(),
        };
        let key = (doc.kind.clone(), ns, doc.metadata.name.clone());
        if !seen.insert(key) {
            issues.push(super::po::tf(
                "{kind} '{name}' declared more than once",
                &[("kind", &doc.kind), ("name", &doc.metadata.name)],
            ));
        }
    }

    for doc in docs {
        let name = &doc.metadata.name;
        match doc.kind.as_str() {
            k::CONTAINER | k::VM => {
                let is_vm = doc.kind == k::VM;
                if let Some(net) = doc.spec.get("network").and_then(|v| v.as_str()) {
                    if !is_builtin_net(net, is_vm) && !networks.contains(net) {
                        issues.push(super::po::tf(
                            "{kind} '{name}' → network '{net}' is not declared nor does it exist",
                            &[("kind", &doc.kind), ("name", name), ("net", net)],
                        ));
                    }
                }
                for vref in volume_refs(doc) {
                    if !volumes.contains(&vref) {
                        issues.push(super::po::tf(
                            "{kind} '{name}' → volume '{vref}' is not declared (Volume/Storage) nor does it exist",
                            &[("kind", &doc.kind), ("name", name), ("vref", &vref)],
                        ));
                    }
                }
                // `Vm.volumes` is a list of OBJECTS `{name, mountPath}` (not the
                // docker string-syntax of the Container) — resolve `name` of each one.
                if is_vm {
                    if let Some(seq) = doc.spec.get("volumes").and_then(|v| v.as_sequence()) {
                        for vname in seq
                            .iter()
                            .filter_map(|it| it.get("name"))
                            .filter_map(|v| v.as_str())
                        {
                            if !volumes.contains(vname) {
                                issues.push(super::po::tf(
                                    "Vm '{name}' → volume '{vname}' is not declared (Volume/Storage) nor does it exist",
                                    &[("name", name), ("vname", vname)],
                                ));
                            }
                        }
                    }
                }
                // `Container.secret: [names]` — each one must be a Secret.
                if let Some(seq) = doc.spec.get("secret").and_then(|v| v.as_sequence()) {
                    for sref in seq.iter().filter_map(|v| v.as_str()) {
                        if !secrets.contains(sref) {
                            issues.push(super::po::tf(
                                "{kind} '{name}' → secret '{sref}' is not a declared or existing Secret",
                                &[("kind", &doc.kind), ("name", name), ("sref", sref)],
                            ));
                        }
                    }
                }
                // `Container.config: [names]` — each one must be a Config (the
                // cleartext sibling). Keeps the example self-contained: a
                // reference to an undeclared Config fails validate, just as a
                // secret does.
                if let Some(seq) = doc.spec.get("config").and_then(|v| v.as_sequence()) {
                    for cref in seq.iter().filter_map(|v| v.as_str()) {
                        if !configs.contains(cref) {
                            issues.push(super::po::tf(
                                "{kind} '{name}' → config '{cref}' is not a declared or existing Config",
                                &[("kind", &doc.kind), ("name", name), ("cref", cref)],
                            ));
                        }
                    }
                }
                // `credentials.password.secret` must resolve to a Secret too
                // (#823). `CredentialsSpec::validate` only checks the name's
                // FORMAT — existence is "a question for the moment it is read" —
                // so a dangling name passed `validate` and `apply` with rc 0 and
                // only surfaced at `container ls --credentials --reveal`. Gate it
                // in the graph, exactly like `secret: []` above.
                if let Some(sref) = doc
                    .spec
                    .get("credentials")
                    .and_then(|v| v.get("password"))
                    .and_then(|v| v.get("secret"))
                    .and_then(|v| v.as_str())
                {
                    if !secrets.contains(sref) {
                        issues.push(super::po::tf(
                            "{kind} '{name}' → credentials.password.secret '{sref}' is not a declared or existing Secret",
                            &[("kind", &doc.kind), ("name", name), ("sref", sref)],
                        ));
                    }
                }
            }
            k::POD => {
                // A Pod names the network its shared netns attaches to, and
                // `create_pod` used to drop it on the floor (see `PodSpec.network`) —
                // now it is honoured, so a name that resolves to nothing is an
                // apply that fails halfway instead of a validate that says so.
                // `host`/`none` are the default and mean «the pod's own netns».
                if let Some(net) = doc.spec.get("network").and_then(|v| v.as_str()) {
                    if !is_builtin_net(net, false) && !networks.contains(net) {
                        issues.push(super::po::tf(
                            "Pod '{name}' → network '{net}' is not declared nor does it exist",
                            &[("name", name), ("net", net)],
                        ));
                    }
                }
            }
            k::VOLUME => {
                // A network share's `passwordSecret` references a Secret (the mount
                // reads that Secret's `password` key — `storage::resolve_password`).
                //
                // Read from INSIDE the block: `kind: Storage` folded into
                // `kind: Volume`, so the field moved from `spec.passwordSecret` to
                // `spec.<nfs|cifs|webdav>.passwordSecret`. Looking at the old place
                // would silently stop validating it — a check that quietly stops
                // running is worse than one that was never written.
                let sref = ["nfs", "cifs", "webdav"].iter().find_map(|b| {
                    doc.spec
                        .get(b)
                        .and_then(|v| v.get("passwordSecret"))
                        .and_then(|v| v.as_str())
                });
                if let Some(sref) = sref {
                    if !secrets.contains(sref) {
                        issues.push(super::po::tf(
                            "Volume '{name}' → passwordSecret '{sref}' is not a declared or existing Secret",
                            &[("name", name), ("sref", sref)],
                        ));
                    } else if let Some(Some(keys)) = declared_secret_keys.get(sref) {
                        // Only when we know the keys (inline Secret without fromEnvFile):
                        // then we can assert with certainty that `password` is missing.
                        if !keys.contains("password") {
                            issues.push(super::po::tf(
                                "Volume '{name}' → passwordSecret '{sref}': the Secret does not declare the 'password' key (the mount reads exactly that key)",
                                &[("name", name), ("sref", sref)],
                            ));
                        }
                    }
                }
            }
            k::FIREWALL_POLICY => {
                let scope = doc
                    .spec
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .unwrap_or("container");
                // FirewallPolicy requires `direction` ∈ {ingress, egress} — catch it
                // HERE (before the apply creates anything) instead of only at apply.
                if doc.kind == k::FIREWALL_POLICY {
                    let dir = doc.spec.get("direction").and_then(|v| v.as_str());
                    if !matches!(dir, Some("ingress" | "egress")) {
                        issues.push(super::po::tf(
                            "FirewallPolicy '{name}' → direction is required and ∈ {{ingress, egress}}",
                            &[("name", name)],
                        ));
                    } else if dir == Some("ingress") && scope == "network" {
                        // Same incompatibility the apply rejects — catch it beforehand.
                        issues.push(super::po::tf(
                            "FirewallPolicy '{name}' → scope: network is only supported with direction: egress",
                            &[("name", name)],
                        ));
                    }
                }
                // ADR-0024: `target` names ONE workload, `selector` names a set.
                // Both is a contradiction, and on a firewall a contradiction is
                // not something to resolve by precedence; neither leaves the
                // policy with nothing to govern, which is the silent-no-op
                // shape this repo keeps finding.
                let has_target = doc
                    .spec
                    .get("target")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| !t.is_empty());
                let has_selector = doc.spec.get("selector").is_some();
                if has_target && has_selector {
                    issues.push(super::po::tf(
                        "{kind} '{name}' → names both a target and a selector — pick one (ADR-0024)",
                        &[("kind", &doc.kind), ("name", name)],
                    ));
                } else if !has_target && !has_selector {
                    issues.push(super::po::tf(
                        "{kind} '{name}' → names neither a target nor a selector — it would govern nothing",
                        &[("kind", &doc.kind), ("name", name)],
                    ));
                } else if has_selector && scope != "container" {
                    // A selector reads the labels a CONTAINER record carries. A
                    // network, a VM and a system container have no such labels,
                    // and a selector that silently matched nothing there would
                    // be the no-op this ADR exists to avoid.
                    issues.push(super::po::tf(
                        "{kind} '{name}' → a selector only works with scope: container (got '{scope}'), because it reads a container's labels",
                        &[("kind", &doc.kind), ("name", name), ("scope", scope)],
                    ));
                }
                if !matches!(scope, "container" | "network" | "vm" | "systemcontainer") {
                    // Message consistent with the apply (which also rejects the scope).
                    issues.push(super::po::tf(
                        "{kind} '{name}' → invalid scope '{scope}' (use container|network|vm|systemcontainer)",
                        &[("kind", &doc.kind), ("name", name), ("scope", scope)],
                    ));
                } else if let Some(target) = doc
                    .spec
                    .get("target")
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.is_empty())
                {
                    // scope: network → the target is a NETWORK; otherwise, a Container.
                    if scope == "network" {
                        if !networks.contains(target) {
                            issues.push(super::po::tf(
                                "{kind} '{name}' (scope network) → target '{target}' is not a declared or existing Network",
                                &[("kind", &doc.kind), ("name", name), ("target", target)],
                            ));
                        }
                    } else if scope == "systemcontainer" {
                        if !system_containers.contains(target) {
                            issues.push(super::po::tf(
                                "{kind} '{name}' (scope systemcontainer) → target '{target}' is not a declared or registered SystemContainer",
                                &[("kind", &doc.kind), ("name", name), ("target", target)],
                            ));
                        }
                    } else if scope == "vm" {
                        // The declared and existing VMs resolve here too; whether
                        // the VM's backend has a firewall is the apply's question
                        // (ADR-0052), not the graph's.
                        //
                        // The apply reads a bare target as the VM of `default`
                        // and of no other namespace, so it is asked the same way
                        // here: resolving `web` through a `prod/web` let the VM be
                        // created open before the policy failed to find it.
                        let (ns, vm) = manifest::split_plan_name(target);
                        let reference = manifest::scoped_plan_name(ns, vm);
                        let known = |r: &String| {
                            existing_scoped.contains(r)
                                || docs
                                    .iter()
                                    .any(|d| d.kind == k::VM && &manifest::plan_name(d) == r)
                        };
                        let elsewhere = docs
                            .iter()
                            .find(|d| d.kind == k::VM && d.metadata.name == vm)
                            .map(manifest::plan_name);
                        match elsewhere {
                            _ if known(&reference) => {}
                            Some(other) => issues.push(super::po::tf(
                                "{kind} '{name}' (scope vm) → there is no VM '{target}'; this manifest declares '{other}' — write `target: {other}`",
                                &[
                                    ("kind", &doc.kind),
                                    ("name", name),
                                    ("target", target),
                                    ("other", &other),
                                ],
                            )),
                            None => issues.push(super::po::tf(
                                "{kind} '{name}' (scope vm) → target '{target}' is not a declared or existing VirtualMachine",
                                &[("kind", &doc.kind), ("name", name), ("target", target)],
                            )),
                        }
                    } else if let Some(why) = container_scope_target_problem(
                        &doc.kind,
                        name,
                        target,
                        &plain_containers,
                        &declared_vms,
                    ) {
                        issues.push(why);
                    } else {
                        match resolve_ref(target) {
                            Resolution::Resolved => {}
                            Resolution::Ambiguous(c) => {
                                issues.push(ambiguity_issue(&doc.kind, name, target, &c))
                            }
                            Resolution::NotFound => issues.push(super::po::tf(
                                "{kind} '{name}' → target '{target}' is not a declared or existing Container",
                                &[("kind", &doc.kind), ("name", name), ("target", target)],
                            )),
                        }
                    }
                }
            }
            k::NETWORK_ACCESS_RULE => {
                // `direction` ∈ {ingress, egress} — same check as
                // `FirewallPolicy`'s, caught here before `apply` creates anything.
                let dir = doc.spec.get("direction").and_then(|v| v.as_str());
                if !matches!(dir, Some("ingress" | "egress")) {
                    issues.push(super::po::tf(
                        "NetworkAccessRule '{name}' → direction is required and ∈ {{ingress, egress}}",
                        &[("name", name)],
                    ));
                }
                // No `scope: network` for this Kind — a rule always targets a
                // container, never a network's egress policy.
                if let Some(target) = doc.spec.get("target").and_then(|v| v.as_str()) {
                    if let Some(why) = container_scope_target_problem(
                        &doc.kind,
                        name,
                        target,
                        &plain_containers,
                        &declared_vms,
                    ) {
                        issues.push(why);
                    } else {
                        match resolve_ref(target) {
                            Resolution::Resolved => {}
                            Resolution::Ambiguous(c) => {
                                issues.push(ambiguity_issue(&doc.kind, name, target, &c))
                            }
                            Resolution::NotFound => issues.push(super::po::tf(
                                "{kind} '{name}' → target '{target}' is not a declared or existing Container",
                                &[("kind", &doc.kind), ("name", name), ("target", target)],
                            )),
                        }
                    }
                }
            }
            k::HTTP_ROUTE | k::INGRESS => {
                // Each backend.service must be a declared/existing Container;
                // the tls.secretRef (if used) a Secret. Reuses the typed parser to
                // avoid duplicating the schema (and catches an invalid spec right away).
                // `kind: Ingress` (k8s-shaped) is converted to the same HttpRouteSpec.
                let parsed = if doc.kind == k::INGRESS {
                    super::httproute::ingress_spec_of(doc)
                } else {
                    manifest::spec_of::<super::httproute::HttpRouteSpec>(doc)
                };
                match parsed {
                    Ok(spec) => {
                        if let Err(e) = super::httproute::validate_spec(name, &spec) {
                            issues.push(e.to_string());
                        }
                        if let Some(pool) = &spec.pool {
                            let declared = docs
                                .iter()
                                .any(|d| d.kind == k::IPPOOL && &d.metadata.name == pool);
                            if !declared && super::ippool::pool_get(pool).is_none() {
                                issues.push(super::po::tf(
                                    "{kind} '{name}' → pool '{pool}' is not a declared or existing IPPool",
                                    &[("kind", &doc.kind), ("name", name), ("pool", pool)],
                                ));
                            }
                        }
                        for rule in &spec.rules {
                            for pr in &rule.paths {
                                // A `kubernetes:` backend names a Service in a
                                // cluster, which this stack neither declares nor
                                // creates: "not a declared or existing
                                // Container" would be a false complaint about a
                                // perfectly valid route.
                                // `kubernetes` present at all means this is not a
                                // container reference to resolve: either it is a
                                // Service backend (nothing in this stack declares
                                // it) or the backend named BOTH, which the
                                // HTTPRoute validator already refuses by position
                                // — and a second complaint about a container that
                                // was never the point only buries the first.
                                if pr.backend.kubernetes.is_some() {
                                    continue;
                                }
                                let Some(svc_name) = &pr.backend.service else {
                                    continue;
                                };
                                match resolve_ref(svc_name) {
                                    Resolution::Resolved => {}
                                    Resolution::Ambiguous(c) => {
                                        issues.push(ambiguity_issue(&doc.kind, name, svc_name, &c))
                                    }
                                    Resolution::NotFound => issues.push(super::po::tf(
                                        "HTTPRoute '{name}' → backend '{service}' is not a declared or existing Container",
                                        &[("name", name), ("service", svc_name)],
                                    )),
                                }
                            }
                        }
                        if let Some(tls) = &spec.tls {
                            if tls.mode.as_deref() == Some("secretRef") {
                                if let Some(sref) = &tls.secret_ref {
                                    if !secrets.contains(sref) {
                                        issues.push(super::po::tf(
                                            "HTTPRoute '{name}' → tls.secretRef '{sref}' is not a declared or existing Secret",
                                            &[("name", name), ("sref", sref)],
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => issues.push(e.to_string()),
                }
            }
            k::IP_ADDRESS => {
                // Its `pool` must be a declared/existing IPPool — the same check
                // an HTTPRoute's `pool` gets, so the example stays self-contained
                // and a claim against an undeclared pool fails validate.
                match manifest::spec_of::<super::ipaddress::IpAddressSpec>(doc) {
                    Ok(spec) => {
                        let declared = docs
                            .iter()
                            .any(|d| d.kind == k::IPPOOL && d.metadata.name == spec.pool);
                        if !declared && super::ippool::pool_get(&spec.pool).is_none() {
                            issues.push(super::po::tf(
                                "{kind} '{name}' → pool '{pool}' is not a declared or existing IPPool",
                                &[("kind", &doc.kind), ("name", name), ("pool", &spec.pool)],
                            ));
                        }
                    }
                    Err(e) => issues.push(e.to_string()),
                }
            }
            k::SNAPSHOT => {
                // Its target must be a declared/existing VM or Volume — the same
                // self-containment check an IPAddress's `pool` gets. `targetKind`
                // must be one the engine can snapshot (VirtualMachine | Volume).
                match manifest::spec_of::<super::snapshot::SnapshotSpec>(doc) {
                    Ok(spec) => {
                        let canon = manifest::canonical_kind(&spec.target_kind);
                        let resolved = match canon {
                            k::VOLUME => volumes.contains(&spec.target_name),
                            k::VM => {
                                declared_vms.contains(&spec.target_name)
                                    || existing_workloads
                                        .iter()
                                        .any(|w| w.name == spec.target_name)
                            }
                            _ => {
                                issues.push(super::po::tf(
                                    "Snapshot '{name}' → targetKind '{kind}' is not snapshottable (use VirtualMachine or Volume)",
                                    &[("name", name), ("kind", &spec.target_kind)],
                                ));
                                continue;
                            }
                        };
                        if !resolved {
                            issues.push(super::po::tf(
                                "Snapshot '{name}' → target '{target}' is not a declared or existing {kind}",
                                &[("name", name), ("target", &spec.target_name), ("kind", canon)],
                            ));
                        }
                    }
                    Err(e) => issues.push(e.to_string()),
                }
            }
            k::DEPENDENCY => {
                // `from` and each `to` must be declared/existing containers.
                let from = doc.spec.get("from").and_then(|v| v.as_str());
                match from {
                    Some(f) => match resolve_ref(f) {
                        Resolution::Resolved => {}
                        Resolution::Ambiguous(c) => {
                            issues.push(ambiguity_issue(&doc.kind, name, f, &c))
                        }
                        Resolution::NotFound => issues.push(super::po::tf(
                            "Dependency '{name}' → from '{f}' is not a declared or existing Container",
                            &[("name", name), ("f", f)],
                        )),
                    },
                    None => issues.push(super::po::tf(
                        "Dependency '{name}' → `from` is required",
                        &[("name", name)],
                    )),
                }
                // `to` can be a scalar OR a list.
                let tos: Vec<&str> = match doc.spec.get("to") {
                    Some(v) if v.is_string() => v.as_str().into_iter().collect(),
                    Some(v) => v
                        .as_sequence()
                        .map(|s| s.iter().filter_map(|x| x.as_str()).collect())
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                if tos.is_empty() {
                    issues.push(super::po::tf(
                        "Dependency '{name}' → `to` cannot be empty",
                        &[("name", name)],
                    ));
                }
                for t in tos {
                    match resolve_ref(t) {
                        Resolution::Resolved => {}
                        Resolution::Ambiguous(c) => {
                            issues.push(ambiguity_issue(&doc.kind, name, t, &c))
                        }
                        Resolution::NotFound => issues.push(super::po::tf(
                            "Dependency '{name}' → to '{t}' is not a declared or existing Container",
                            &[("name", name), ("t", t)],
                        )),
                    }
                }
            }
            k::SERVICE => {
                // A Service selects workloads by label (ADR-0032). An EMPTY
                // `selector.matchLabels` can never match anything — `matches_labels`
                // is false on an empty set — so the Service is permanently dead and
                // resolves to nothing for the life of the manifest. `apply` already
                // warns about it; refuse it here, before it is applied.
                //
                // A NON-empty selector is matched, by the SAME `matches_labels` the
                // DNS index and `match_count` use, against what is declared in this
                // manifest AND what already runs on the machine, both scoped to the
                // Service's namespace (`match_count` scopes the same way). Matching
                // NEITHER means nothing answers the Service's name YET, which is an
                // ADVISORY and not a refusal — the reason is where it is pushed. The
                // graph seeing the LABELS of the existing workloads is what keeps it
                // quiet for a Service resolving against a live-but-undeclared
                // backend: `existing_workloads` carries exactly those labels.
                match manifest::spec_of::<super::service::ServiceSpec>(doc) {
                    Ok(spec) => {
                        let sel = &spec.selector.match_labels;
                        let svc_ns = doc.metadata.namespace.as_deref().unwrap_or("default");
                        if sel.is_empty() {
                            issues.push(super::po::tf(
                                "Service '{name}' → selector.matchLabels is empty; it selects no workload and can never resolve",
                                &[("name", name)],
                            ));
                        } else {
                            let declared_match = docs
                                .iter()
                                .filter(|d| workload_kinds(d.kind.as_str()))
                                .filter(|d| {
                                    d.metadata
                                        .namespace
                                        .as_deref()
                                        .unwrap_or("default")
                                        .eq_ignore_ascii_case(svc_ns)
                                })
                                .any(|d| delonix_sdn::matches_labels(&d.metadata.labels, sel));
                            let existing_match = existing_workloads
                                .iter()
                                .filter(|w| w.namespace.eq_ignore_ascii_case(svc_ns))
                                .any(|w| delonix_sdn::matches_labels(&w.labels, sel));
                            if !declared_match && !existing_match {
                                // ADVISORY, not an issue: ADR-0045 says so, and
                                // ADR-0066 has the VIP answer an RST while no
                                // backend is ready. Refusing made the normal
                                // order impossible — the Service applied before
                                // its workloads (a GitOpsSource pass, a
                                // scale-up). See the test for the full why.
                                advisories.push(super::po::tf(
                                    "Service '{name}' → selector matches no declared or existing workload in namespace '{ns}'; nothing answers its name yet",
                                    &[("name", name), ("ns", svc_ns)],
                                ));
                            }
                        }
                    }
                    Err(e) => issues.push(e.to_string()),
                }
            }
            k::TELEMETRY => {
                // ADR-0124 D1. A telemetry pipeline that is wrong is silent by
                // nature — the collector starts, the exporter reports success,
                // and the destination stores nothing — so `validate` is the
                // loud moment. The typed parse also catches a spec the
                // unknown-field warning would only whisper about.
                match manifest::spec_of::<super::telemetry::TelemetrySpec>(doc) {
                    Ok(spec) => {
                        if let Err(e) = super::telemetry::validate_spec(name, &spec) {
                            issues.push(e.to_string());
                        }
                    }
                    Err(e) => issues.push(e.to_string()),
                }
            }
            _ => {}
        }
    }
    // Two firewall policies claiming the SAME (target, direction) is silent data
    // loss on a security surface: `apply_fw_doc` REPLACES the rules of a
    // direction, so the second document wipes the first's rules while both
    // report success. Measured: `stack validate` said "OK — all references
    // resolved" for exactly that manifest.
    //
    // Refused rather than merged, unlike `kind: Dependency` (which merges by
    // target when it lowers). A Dependency states one peer's access and several
    // of them plainly add up; a FirewallPolicy states the WHOLE desired state of
    // a direction — `defaultPolicy` included — so two of them are two different
    // answers to the same question, and on a firewall a contradiction must not
    // be resolved by document order.
    let mut seen: std::collections::HashMap<(String, String, String), String> = Default::default();
    for doc in docs.iter().filter(|d| d.kind == k::FIREWALL_POLICY) {
        let get = |k: &str, dflt: &str| {
            doc.spec
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or(dflt)
                .to_string()
        };
        let key = (
            get("target", ""),
            get("direction", ""),
            get("scope", "container"),
        );
        if key.0.is_empty() || key.1.is_empty() {
            continue; // already reported by the checks above
        }
        match seen.get(&key) {
            Some(first) => issues.push(super::po::tf(
                "FirewallPolicy '{name}' and '{first}' both define {direction} for '{target}' — \
                 a policy is the WHOLE desired state of a direction, so the second would \
                 silently replace the first; merge them into one document",
                &[
                    ("name", &doc.metadata.name),
                    ("first", first),
                    ("direction", &key.1),
                    ("target", &key.0),
                ],
            )),
            None => {
                seen.insert(key, doc.metadata.name.clone());
            }
        }
    }

    // A `kind: RuntimePolicy` document is not identified by its `metadata.name`
    // at all — `apply` always writes the SAME `<root>/policy.json`, whatever
    // name the document carries. So the generic "declared more than once"
    // check above (keyed on name) cannot catch two DIFFERENTLY-named
    // RuntimePolicy documents — and unlike `FirewallPolicy`'s (target,
    // direction) pair, there is no key to widen: every document collides with
    // every other one, always. The second would silently overwrite the first's
    // ceiling while both reported success.
    let policies: Vec<&str> = docs
        .iter()
        .filter(|d| d.kind == k::RUNTIME_POLICY)
        .map(|d| d.metadata.name.as_str())
        .collect();
    if policies.len() > 1 {
        issues.push(super::po::tf(
            "RuntimePolicy: {names} all apply to the same node ceiling ({path}) — the \
             manifest can declare only one, or the last one applied wins in silence",
            &[("names", &policies.join(", ")), ("path", "policy.json")],
        ));
    }

    // A VM shape the reshape would refuse (a ceiling of 0, or below the boot
    // size) is refused HERE, before any apply — an apply authorised to
    // reboot would otherwise stop the VM and only then hear about it.
    for d in docs.iter().filter(|d| d.kind == k::VM) {
        if let Some(problem) = super::vm::shape_problem(d) {
            issues.push(problem);
        }
    }
    // A container name the apply's `run` would refuse, refused here with the
    // same words, so neither `validate` nor `plan` answers OK or «to create»
    // to it.
    for d in docs.iter().filter(|d| d.kind == k::CONTAINER) {
        if let Some(problem) = super::container::name_problem(d) {
            issues.push(problem);
        }
    }
    // A pull source the apply would refuse (its URL, ref, path, interval or
    // an unknown field) is refused here too, so `validate` never says OK to a
    // source the apply turns down.
    for d in docs.iter().filter(|d| d.kind == k::GITOPS_SOURCE) {
        if let Some(problem) = super::gitops::spec_problem(d) {
            issues.push(problem);
        }
    }
    // A Volume's `accessModes` against the Pods that mount it (ADR-0123 D4).
    issues.extend(super::volume::access_mode_issues(docs));

    (issues, advisories)
}

/// Handles the `init` of this group (see `cmd::scaffold`).
/// The generator behind `stack init`/`vm init`, exposed so `delonix init` can dispatch to
/// it after DETECTING which one the directory calls for (`cmd::init`) instead of copying it.
#[allow(clippy::too_many_arguments)] // mirrors the `StackCmd::Init`/`VmCmd::Init` clap variant 1:1
pub(crate) fn init_for(
    target: super::scaffold::Target,
    dir: PathBuf,
    name: Option<String>,
    image: Option<String>,
    force: bool,
    template: Option<String>,
    template_version: Option<String>,
    up: bool,
    edge: super::scaffold::EdgeArgs,
) -> Result<()> {
    let name = super::scaffold::project_name(name, &dir);
    super::scaffold::init(
        target,
        &super::scaffold::InitOpts {
            dir,
            name,
            image,
            force,
            template,
            template_version,
            up,
            edge,
        },
    )
}

#[cfg(test)]
mod depends_on_tests {
    use delonix_compute::pod::PodCondition;
    use delonix_model::records::Status;

    fn pods(yaml: &str) -> Vec<super::manifest::ManifestDoc> {
        // Each `pod()` ends its document with `---`; the last one would be an
        // empty document.
        let yaml = yaml.trim_end().trim_end_matches("---");
        super::manifest::load_str(yaml, "t").unwrap_or_else(|e| panic!("{e}"))
    }

    fn pod(name: &str, extra: &str) -> String {
        format!(
            "apiVersion: delonix.io/v1\nkind: Pod\nmetadata: {{ name: {name} }}\nspec:\n  containers: [{{ name: c, image: alpine }}]\n{extra}---\n"
        )
    }

    /// ADR-0127: what `dependsOn` names must be a Pod of the manifest, not the
    /// Pod itself, and the order must have no cycle.
    #[test]
    fn unknown_self_and_cyclic_dependencies_are_refused_by_the_validate() {
        let ok =
            pods(&(pod("db", "") + &pod("app", "  dependsOn: [{ pod: db, condition: Ready }]\n")));
        assert!(super::pod_dependency_problems(&ok).is_empty());

        let unknown = pods(&pod(
            "app",
            "  dependsOn: [{ pod: redis, condition: Started }]\n",
        ));
        let p = super::pod_dependency_problems(&unknown);
        assert!(p.len() == 1 && p[0].contains("'redis'"), "{p:?}");

        let me = pods(&pod(
            "app",
            "  dependsOn: [{ pod: app, condition: Ready }]\n",
        ));
        let p = super::pod_dependency_problems(&me);
        assert!(p.len() == 1 && p[0].contains("itself"), "{p:?}");

        let cycle = pods(
            &(pod("a", "  dependsOn: [{ pod: b, condition: Ready }]\n")
                + &pod("b", "  dependsOn: [{ pod: c, condition: Ready }]\n")
                + &pod("c", "  dependsOn: [{ pod: a, condition: Ready }]\n")),
        );
        let p = super::pod_dependency_problems(&cycle);
        assert!(
            p.len() == 1 && p[0].contains("a -> b -> c -> a"),
            "the cycle is named as its path: {p:?}"
        );
        // And the refusal reaches the validate the apply runs.
        assert!(super::validate_graph_with(&cycle, &[], &[], &[], &[])
            .iter()
            .any(|i| i.contains("cycle")));
    }

    /// A Pod with `replicas` is depended on by the name it is written under.
    #[test]
    fn a_replicated_pod_is_named_by_its_written_name() {
        let d = pods(
            &(pod("db", "  replicas: 2\n")
                + &pod("app", "  dependsOn: [{ pod: db, condition: Ready }]\n")),
        );
        assert!(super::pod_dependency_problems(&d).is_empty());
        let db: Vec<_> = d
            .iter()
            .filter(|x| super::written_pod_name(x) == "db")
            .map(|x| x.metadata.name.clone())
            .collect();
        assert_eq!(db, vec!["db-0", "db-1"]);
    }

    #[test]
    fn a_condition_has_no_default() {
        let r: Result<delonix_compute::pod::PodDependency, _> = serde_yaml::from_str("{ pod: db }");
        assert!(r.is_err(), "the condition must be written");
    }

    #[test]
    fn each_condition_reads_the_members_as_compose_does() {
        let st = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        use PodCondition::*;
        // Ready: every member running, or healthy where it has a probe.
        assert!(super::pod_condition_met(
            Ready,
            &st(&["running", "healthy"]),
            &[Status::Running, Status::Running]
        ));
        assert!(!super::pod_condition_met(
            Ready,
            &st(&["running", "starting"]),
            &[Status::Running, Status::Running]
        ));
        assert!(!super::pod_condition_met(
            Ready,
            &st(&["unhealthy"]),
            &[Status::Running]
        ));
        // Started: the process ran, whatever became of it.
        assert!(super::pod_condition_met(
            Started,
            &st(&["starting"]),
            &[Status::Running]
        ));
        assert!(super::pod_condition_met(
            Started,
            &st(&["failed"]),
            &[Status::Failed(1)]
        ));
        assert!(!super::pod_condition_met(
            Started,
            &st(&["created"]),
            &[Status::Created]
        ));
        // Completed: every member exited 0.
        assert!(super::pod_condition_met(
            Completed,
            &st(&["stopped"]),
            &[Status::Stopped]
        ));
        assert!(!super::pod_condition_met(
            Completed,
            &st(&["failed"]),
            &[Status::Failed(1)]
        ));
        assert!(!super::pod_condition_met(
            Completed,
            &st(&["running"]),
            &[Status::Running]
        ));
        // No member is never a condition met.
        assert!(!super::pod_condition_met(Started, &[], &[]));
    }
}

#[cfg(test)]
mod tests {

    /// The SystemContainer fallback is open only to a manifest that declares
    /// none: a Gateway-only one plans from the records when the provider is out
    /// of reach, one that declares a SystemContainer still needs the provider.
    #[test]
    fn only_a_manifest_without_system_containers_may_plan_from_the_records() {
        let load = |kind: &str, spec: &str| {
            super::manifest::load_str(
                &format!(
                    "apiVersion: delonix.io/v1\nkind: {kind}\nmetadata: {{ name: x }}\nspec: {spec}\n"
                ),
                "t",
            )
            .unwrap()
        };
        let gateway = load("Gateway", "{ provider: cloudflare, localPort: 18090 }");
        assert!(super::declares_no_system_container(&gateway));
        assert!(super::declares_no_system_container(&[]));
        let sc = load("SystemContainer", "{ image: alpine:3.20 }");
        assert!(!super::declares_no_system_container(&sc));
    }

    /// The refusal reads «… does not authorise destroying {what}», and `{what}`
    /// comes from `KindFacts::replace_loss`, translated at the call site. `po::t`
    /// falls back to English on a miss, so a payload with no catalog entry ships a
    /// half-Portuguese sentence that no gate would notice: `lang_ratchet` counts
    /// PORTUGUESE left in the source, not English left out of the catalog. This
    /// test is that missing gate.
    ///
    /// It iterates the table rather than a written-out list, so a Kind that
    /// declares a new loss tomorrow fails here until it is translated.
    #[test]
    fn every_declared_loss_is_translated() {
        let catalog = include_str!("../../data/pt.po");
        let mut seen = 0;
        for f in super::super::kinds::all() {
            let what = match f.replace_loss {
                super::super::kinds::ReplaceLoss::Rebuilt => continue,
                super::super::kinds::ReplaceLoss::Always(w)
                | super::super::kinds::ReplaceLoss::WhenPlanned(w) => w,
            };
            let msgid = format!("msgid \"{what}\"");
            assert!(
                catalog.contains(&msgid),
                "{}: pt.po has no {msgid} — the refusal would say «não autoriza \
                 destruir {what}», in English, to a Portuguese operator",
                f.kind
            );
            seen += 1;
        }
        // Asserted so the loop cannot pass by iterating nothing: a `filter` that
        // stopped matching would make every assertion above vacuous.
        assert_eq!(seen, 6, "the table stopped declaring the measured losses");

        // And the sentence that carries them. The `\` continuation in the literal
        // collapses to a single space, which is what the msgid has to spell.
        let template = "msgid \"{key}: {reason} — pass `--replace {key}` to destroy it; \
                        `--replace all` does not authorise destroying {what}\"";
        assert!(catalog.contains(template), "pt.po has no {template}");
    }
    #[test]
    fn a_change_digest_follows_the_machine_value() {
        let mut a = a_change("Container", "web");
        a.diffs.push(reconcile::FieldDiff {
            field: "memory".into(),
            from: Some("64M".into()),
            to: Some("128M".into()),
            hot: true,
            reboot: false,
        });
        let before = change_digest(&a);
        assert_eq!(
            before,
            change_digest(&a.clone()),
            "same change, same digest"
        );
        a.diffs[0].from = Some("96M".into());
        assert_ne!(
            before,
            change_digest(&a),
            "someone edited the machine: the plan is stale"
        );
    }

    #[test]
    fn a_container_scope_policy_naming_a_vm_is_refused_but_a_pod_is_a_valid_target() {
        let d = manifest::load_str(
            "\
apiVersion: delonix.io/v1
kind: Pod
metadata: { name: pp }
spec: { containers: [{ name: a, image: alpine }] }
---
apiVersion: delonix.io/v1
kind: VirtualMachine
metadata: { name: vv }
spec: { disk: x }
---
apiVersion: delonix.io/v1
kind: Container
metadata: { name: cc }
spec: { image: alpine }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: p1 }
spec: { target: pp, direction: ingress, defaultPolicy: deny, rules: [] }
---
apiVersion: delonix.io/v1
kind: NetworkAccessRule
metadata: { name: r1 }
spec: { target: vv, direction: ingress, port: '80' }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: ok }
spec: { target: cc, direction: ingress, defaultPolicy: deny, rules: [] }
",
            "t",
        )
        .unwrap();
        let issues = validate_graph_with(&d, &[], &[], &[], &[]);
        // The VM is refused; the Pod `pp` (named by `p1`) and the Container are not.
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("scope: vm"), "{issues:?}");
    }

    /// A `scope: vm` target is a VM reference: a bare name is the VM of
    /// `default`. Resolving it through a homonym in another namespace passed the
    /// validation of a policy whose VM does not exist.
    #[test]
    fn a_vm_policy_target_is_resolved_in_the_namespace_it_names() {
        let issues = |target: &str| {
            let d = manifest::load_str(
                &format!(
                    "apiVersion: delonix.io/v1\nkind: VirtualMachine\nmetadata: {{ name: web, namespace: prod }}\nspec: {{ disk: x }}\n---\napiVersion: delonix.io/v1\nkind: NetworkPolicy\nmetadata: {{ name: p }}\nspec: {{ target: {target}, scope: vm, direction: ingress, defaultPolicy: deny, rules: [] }}\n"
                ),
                "t",
            )
            .unwrap();
            validate_graph_with(&d, &[], &[], &[], &[])
        };
        assert_eq!(issues("prod/web"), Vec::<String>::new());
        let bare = issues("web");
        assert_eq!(bare.len(), 1, "{bare:?}");
        assert!(bare[0].contains("`target: prod/web`"), "{bare:?}");
        assert_eq!(issues("dev/other").len(), 1);
    }

    /// **A hot field that nobody compares never converges.**
    ///
    /// `hot_fields(k)` says «this one applies without recreating the resource»
    /// and `converge` has an arm for it — but `diff_fields` iterates
    /// `desired ∪ actual ∪ last`, so a field absent from the compared set never
    /// produces a key, the arm is unreachable, and changing it in an applied
    /// manifest is a NO-OP that `stack plan` reports as «no changes» with
    /// `--detailed-exitcode` 0. A drift gate in CI passes over real drift.
    ///
    /// That is exactly what `netBps`/`netBurst` did until this test existed:
    /// listed as hot, wired into `converge`, and missing from
    /// `RECONCILED_CONTAINER_FIELDS`. It is the field-level twin of the
    /// three-lists-must-agree lesson the AGENTS.md already records at the Kind
    /// level — and, like that one, the symptom hid because every `apply` is
    /// idempotent and converged by the wrong path.
    #[test]
    fn hot_fields_are_a_subset_of_the_compared() {
        for (kind, compared) in compared_fields_table() {
            for hot in super::reconcile::hot_fields_for(kind) {
                assert!(
                    compared.contains(hot),
                    "{kind}: '{hot}' is hot but is not in the compared fields — \
                     the `converge` arm is unreachable and the manifest change \
                     is a no-op that reports success"
                );
            }
        }
    }

    /// **Every compared field of a `kind: Snapshot` is cold, and that is a decision.**
    ///
    /// `snapshot::apply_one` re-points by calling `backend_remove(prev)` first: it
    /// DELETES the snapshot the record names before taking the new one. While the three
    /// target fields were live, a one-word edit to `targetName` was planned as an
    /// `Update`, reported success, and destroyed the only backup of the old target —
    /// measured on the real binary (see `tests/snapshot_repoint.rs`).
    ///
    /// An empty `hot_fields` entry is indistinguishable from a MISSING one, which is how
    /// `kind: Node` became create-only by accident. So this test exists to say that for
    /// `Snapshot` the emptiness is deliberate: the Kind has no field that can be applied
    /// without destroying something, so re-pointing goes through `--replace`, the flag
    /// whose own help says it destroys and recreates the resource.
    #[test]
    fn every_field_of_a_snapshot_is_cold() {
        let compared = compared_fields_table()
            .into_iter()
            .find(|(k, _)| *k == k::SNAPSHOT)
            .expect("Snapshot is in the compared-fields table")
            .1;
        assert!(!compared.is_empty(), "the Snapshot compares nothing at all");
        for f in compared {
            assert_eq!(
                super::reconcile::update_class(k::SNAPSHOT, f),
                super::reconcile::UpdateClass::Replace,
                "Snapshot/{f} is live, so changing it applies in place — and \
                 `apply_one` removes the previous artifact before taking the new one, \
                 which destroys a backup with no authorisation and no mention in the plan"
            );
        }
    }

    fn a_change(kind: &str, name: &str) -> Change {
        Change {
            kind: kind.to_string(),
            name: name.to_string(),
            action: Action::Replace,
            reason: None,
            cold_fields: vec![],
            reboot_fields: vec![],
            owner: None,
            changed: Default::default(),
            conditions: Default::default(),
            diffs: Default::default(),
            plan_digest: None,
        }
    }

    /// The gate is destructive, so the two halves are asymmetric on purpose:
    /// the KIND resolves through the registry (canonical, lowercase, plural,
    /// shortname), the NAME never does.
    #[test]
    fn replace_accepts_every_spelling_of_the_kind() {
        let c = a_change("Pod", "api");
        for t in ["Pod/api", "pod/api", "pods/api", "po/api"] {
            assert!(replace_matches(t, &c), "{t} should authorise");
        }
    }

    /// The bug this closed: only the exact canonical spelling counted, so a
    /// caller who typed `--replace container/web` had their authorisation
    /// silently ignored and the apply refused telling them to pass it.
    #[test]
    fn replace_used_to_ignore_a_lowercase_kind() {
        assert!(replace_matches(
            "container/web",
            &a_change("Container", "web")
        ));
    }

    #[test]
    fn replace_still_accepts_a_bare_name() {
        assert!(replace_matches("web", &a_change("Container", "web")));
    }

    /// Resolving NAMES would be how `--replace` starts authorising a resource
    /// the caller never mentioned.
    #[test]
    fn replace_never_matches_another_resource() {
        let c = a_change("Pod", "api");
        for t in ["pod/web", "web", "network/api", "net/api", "naoexiste/api"] {
            assert!(!replace_matches(t, &c), "{t} must NOT authorise");
        }
    }

    fn with_action(mut c: Change, a: Action) -> Change {
        c.action = a;
        c
    }

    /// The sentence this replaced counted every `Create` in the plan and called
    /// them all EMPTY. A recreated `Container` is rebuilt from its document —
    /// that is what `ReplaceLoss::Rebuilt` MEANS — so the old warning was wrong
    /// about thirty-one of the thirty-six Kinds, and named none of the five it
    /// was right about. The list is now the resources, not the count.
    #[test]
    fn only_a_kind_whose_contents_no_document_carries_is_listed() {
        let changes = vec![
            with_action(a_change("Container", "web"), Action::Create),
            with_action(a_change("Volume", "data"), Action::Create),
            with_action(a_change("Network", "lan"), Action::Create),
            with_action(a_change("VirtualMachine", "db"), Action::Create),
        ];
        let lost = unrestorable(&changes);
        assert_eq!(
            lost.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["Volume/data", "VirtualMachine/db"],
            "only the Kinds whose replace_loss is not Rebuilt: {lost:?}"
        );
        assert_eq!(lost[0].1, "the data in a volume");
    }

    /// `--replace` already names a `Replace` and says what goes with it. Asking
    /// for a second flag about the same act is how an operator learns to pass
    /// both without reading either.
    #[test]
    fn a_replace_is_left_to_the_flag_that_already_names_it() {
        let changes = vec![
            with_action(a_change("Volume", "data"), Action::Replace),
            with_action(a_change("Volume", "logs"), Action::Delete),
            with_action(a_change("Volume", "tmp"), Action::Update),
        ];
        assert!(
            unrestorable(&changes).is_empty(),
            "only a Create is a restore: {:?}",
            unrestorable(&changes)
        );
    }

    /// A `Snapshot` is `WhenPlanned`, which `blocked_changes` reads as «only if
    /// the plan says so». For a `Create` there is no plan reason to read, and
    /// the resource still does not come back: replaying the document takes a
    /// snapshot of TODAY under the old name.
    #[test]
    fn a_recreated_snapshot_is_not_the_backup_it_is_named_after() {
        let changes = vec![with_action(a_change("Snapshot", "nightly"), Action::Create)];
        let lost = unrestorable(&changes);
        assert_eq!(lost.len(), 1, "{lost:?}");
        assert_eq!(lost[0].1, "a backup");
    }

    /// Named, resource by resource. `all` is not a spelling of this flag:
    /// every entry is by construction in the class ADR-0120 D2 kept out of
    /// `--replace all`, because neither the flag nor any line the operator read
    /// would name the resource.
    #[test]
    fn accept_partial_authorises_one_resource_and_not_the_others() {
        let changes = vec![
            with_action(a_change("Volume", "data"), Action::Create),
            with_action(a_change("Volume", "logs"), Action::Create),
        ];
        let lost = unrestorable(&changes);
        let left = unaccepted(&lost, &changes, &["Volume/data".to_string()]);
        assert_eq!(
            left.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["Volume/logs"],
            "{left:?}"
        );
        assert_eq!(
            unaccepted(&lost, &changes, &["all".to_string()]).len(),
            2,
            "`all` must authorise nothing here"
        );
        assert!(
            unaccepted(
                &lost,
                &changes,
                &["Volume/data".to_string(), "volumes/logs".to_string()]
            )
            .is_empty(),
            "every spelling the registry resolves, like --replace"
        );
    }

    /// A cold change on a stopped VM is not announced as live.
    #[test]
    fn an_update_on_a_stopped_vm_does_not_say_live() {
        let mut c = with_action(a_change("VirtualMachine", "db"), Action::Update);
        c.diffs = vec![reconcile::FieldDiff {
            field: "vcpus".into(),
            from: Some("2".into()),
            to: Some("4".into()),
            hot: false,
            reboot: true,
        }];
        let lines = update_lines(&c);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            !lines[0].contains("live") && lines[0].contains("next boot"),
            "{lines:?}"
        );
        c.diffs[0].reboot = false;
        c.diffs[0].hot = true;
        assert!(update_lines(&c)[0].contains("live"));
    }

    #[test]
    fn a_shape_problem_is_not_counted_as_a_reference() {
        assert_eq!(issues_summary(1, 1, 0, 0, 0), "1 invalid VM shape(s)");
        assert_eq!(issues_summary(2, 0, 0, 0, 0), "2 unresolved reference(s)");
        assert_eq!(
            issues_summary(1, 0, 1, 0, 0),
            "1 invalid GitOpsSource spec(s)"
        );
        assert_eq!(issues_summary(1, 0, 0, 1, 0), "1 invalid container name(s)");
        assert_eq!(
            issues_summary(3, 1, 0, 0, 0),
            "2 unresolved reference(s); 1 invalid VM shape(s)"
        );
        // An unreadable spec is its own category and is subtracted from the
        // reference count like the other three.
        assert_eq!(
            issues_summary(1, 0, 0, 0, 1),
            "1 spec(s) the apply would refuse"
        );
        assert_eq!(
            issues_summary(2, 0, 0, 0, 1),
            "1 unresolved reference(s); 1 spec(s) the apply would refuse"
        );
    }

    /// `stack validate` ran the reference graph and two narrow probes, and NOT
    /// the validators that decide whether the spec itself reads. Measured on
    /// `develop` before this: every one of these printed
    /// `stack validate: OK — 1 document(s)` and was then refused by
    /// `stack plan` with `DX-1000`.
    ///
    /// Each case is a refusal that already existed and was simply invisible
    /// from this door: the restart policy on both Kinds (ADR-0007, 2026-12-16),
    /// a NIC `type` (ADR-0068), and the legacy snake_case spelling, which goes
    /// to the same field and so has to answer the same.
    #[test]
    fn validate_refuses_the_specs_the_apply_refuses() {
        let cases = [
            (
                "VirtualMachine, canonical spelling",
                "apiVersion: compute.delonix.io/v1beta1\nkind: VirtualMachine\nmetadata:\n  name: t\nspec:\n  disk: d\n  restartPolicy: alway\n",
                "not a restart policy",
            ),
            (
                "VirtualMachine, legacy spelling of the same field",
                "apiVersion: compute.delonix.io/v1beta1\nkind: VirtualMachine\nmetadata:\n  name: t\nspec:\n  disk: d\n  restart_policy: alway\n",
                "not a restart policy",
            ),
            (
                "VirtualMachine, an extra NIC type",
                "apiVersion: compute.delonix.io/v1beta1\nkind: VirtualMachine\nmetadata:\n  name: t\nspec:\n  disk: d\n  extraNics: [{ type: brige }]\n",
                "is not one of network, bridge, user",
            ),
            (
                "Container",
                "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata:\n  name: c\nspec:\n  image: alpine:3\n  restartPolicy: alway\n",
                "not a restart policy",
            ),
        ];
        for (what, yaml, needle) in cases {
            let docs = manifest::load_str(yaml, what).unwrap_or_else(|e| panic!("{what}: {e}"));
            let p = spec_problem_of(&docs[0])
                .unwrap_or_else(|| panic!("{what}: the spec has to be a validation issue"));
            assert!(p.contains(needle), "{what}: names the problem: {p}");
            assert_eq!(unreadable_spec_count(&docs), 1, "{what}");
        }
    }

    /// The other half of the same change, and the half that caught a real
    /// mistake: the first version of the probe sent a `kind: HTTPRoute`
    /// through the `kind: Ingress` door and turned
    /// `examples/gateway/httproute.yaml` — a published example `plan` accepts
    /// — red with «invalid type: map, expected a sequence».
    ///
    /// A validator that refuses what the engine accepts is worse than the gap
    /// it closes, so the readable spec of each Kind this probe touches is
    /// asserted to be a NON-issue.
    #[test]
    fn a_readable_spec_is_not_a_validation_issue() {
        let good = [
            "apiVersion: compute.delonix.io/v1beta1\nkind: VirtualMachine\nmetadata:\n  name: t\nspec:\n  disk: d\n  restartPolicy: always\n",
            "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata:\n  name: c\nspec:\n  image: alpine:3\n  restartPolicy: on-failure:3\n",
            "apiVersion: networking.delonix.io/v1beta1\nkind: HTTPRoute\nmetadata:\n  name: r\nspec:\n  entrypoints: [{ port: 80 }]\n  rules:\n    - host: a.exemplo.ao\n      paths: [{ path: /, backend: { service: web, port: 80 } }]\n",
        ];
        for yaml in good {
            let docs = manifest::load_str(yaml, "test").unwrap();
            assert_eq!(
                spec_problem_of(&docs[0]),
                None,
                "a readable spec is not an issue: {yaml}"
            );
        }
    }

    /// A VM shape the reshape would refuse is a validation issue, so neither
    /// `stack validate` nor the apply gate lets it reach a reboot.
    #[test]
    fn a_vm_ceiling_below_the_boot_size_fails_validation() {
        let d = manifest::load_str(
            "apiVersion: compute.delonix.io/v1alpha1\nkind: VirtualMachine\nmetadata:\n  name: db\nspec:\n  disk: /x.qcow2\n  vcpus: 4\n  vcpusMax: 2\n",
            "test",
        )
        .unwrap();
        let issues = validate_graph_with(&d, &[], &[], &[], &[]);
        assert!(issues.iter().any(|i| i.contains("vcpusMax")), "{issues:?}");
    }

    /// `semantics-plan-vs-apply`: a Container name the apply's `run` refuses
    /// (`../`, a dot) is a validation issue with the apply's own words, so the
    /// gate `plan` and `apply` share refuses it before anything is listed or
    /// written; a valid name still passes.
    #[test]
    fn a_container_name_the_run_refuses_fails_validation() {
        let doc = |name: &str| {
            manifest::load_str(
                &format!(
                    "apiVersion: delonix.io/v1\nkind: Container\nmetadata: {{ name: \"{name}\" }}\nspec: {{ image: busybox, command: [\"true\"] }}\n"
                ),
                "test",
            )
            .unwrap()
        };
        for bad in ["../../x", "registry.npmjs.org"] {
            let issues = validate_graph_with(&doc(bad), &[], &[], &[], &[]);
            assert_eq!(issues.len(), 1, "{bad}: {issues:?}");
            assert!(
                issues[0].starts_with(&format!("invalid container name '{bad}'")),
                "{issues:?}"
            );
            assert_eq!(name_issue_count(&doc(bad)), 1);
        }
        let ok = validate_graph_with(&doc("web_1-a"), &[], &[], &[], &[]);
        assert!(ok.is_empty(), "{ok:?}");
        assert_eq!(name_issue_count(&doc("web_1-a")), 0);
    }

    /// A pull source the apply would refuse is refused by validation too,
    /// with the apply's own code — `validate` never says OK to it.
    #[test]
    fn a_gitops_source_the_apply_refuses_fails_validation() {
        let doc = |url: &str| {
            manifest::load_str(
                &format!(
                    "apiVersion: gitops.delonix.io/v1alpha1\nkind: GitOpsSource\nmetadata:\n  name: gs\nspec:\n  source:\n    url: {url}\n    path: env/prod\n"
                ),
                "test",
            )
            .unwrap()
        };
        let issues = validate_graph_with(&doc("ext::sh -c id"), &[], &[], &[], &[]);
        assert!(issues.iter().any(|i| i.contains("DX-1601")), "{issues:?}");
        assert_eq!(spec_issue_count(&doc("ext::sh -c id")), 1);
        let ok = validate_graph_with(&doc("file:///srv/repo.git"), &[], &[], &[], &[]);
        assert!(ok.is_empty(), "{ok:?}");
    }

    /// `apply --dry-run` answers what the apply would: it used to render and
    /// return 0 without deciding anything, so a manifest the apply refuses
    /// previewed as fine. The guard here refuses before the machine is read,
    /// which keeps the test off the host's registries; the ownership conflict
    /// (DX-5601) takes the same `decide` and is checked live in `e2e.sh`.
    #[test]
    fn a_dry_run_is_refused_where_the_apply_is() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("source.yaml");
        std::fs::write(
            &file,
            "apiVersion: gitops.delonix.io/v1alpha1\nkind: GitOpsSource\nmetadata:\n  name: cfgs\nspec:\n  source:\n    url: file:///srv/repo.git\n    path: env/prod\n  stack: cfgs\n",
        )
        .unwrap();
        let e = apply(
            Some(file),
            Some("cfgs".into()),
            true,
            Vec::new(),
            Vec::new(),
            false,
            Vec::new(),
        )
        .unwrap_err();
        assert_eq!(e.number(), 1601, "{e}");
    }

    /// `manifest render` is the view without the machine: the same manifest the
    /// dry-run above refuses renders with 0. It used to BE `apply --dry-run`,
    /// and inherited the refusal when the dry-run started to plan. The stack is
    /// the directory's (`render` has no `--name`), so the source targets it.
    #[test]
    fn manifest_render_does_not_take_the_dry_runs_refusals() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cfgs");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("delonix-manifest.yaml");
        std::fs::write(
            &file,
            "apiVersion: gitops.delonix.io/v1alpha1\nkind: GitOpsSource\nmetadata:\n  name: cfgs\nspec:\n  source:\n    url: file:///srv/repo.git\n    path: env/prod\n  stack: cfgs\n",
        )
        .unwrap();
        let dry = apply(
            Some(file.clone()),
            None,
            true,
            Vec::new(),
            Vec::new(),
            false,
            Vec::new(),
        )
        .unwrap_err();
        assert_eq!(dry.number(), 1601, "{dry}");
        super::super::manifestcmd::run(super::super::manifestcmd::ManifestCmd::Render {
            file: Some(file),
        })
        .unwrap();
    }

    /// G1 (ADR-0021): a hand-run plan, prune, apply or validate of the stack a
    /// declared source's passes apply into is refused before it reads the
    /// machine — the bootstrap manifest declares only the source, and that
    /// stack's plan would mark everything the passes applied for deletion.
    /// The apply case carries a dangling reference too, so with the guard
    /// removed it stops at the graph check (another error) and creates nothing.
    #[test]
    fn a_hand_run_command_on_a_sources_own_stack_is_refused_everywhere() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("source.yaml");
        std::fs::write(
            &file,
            "apiVersion: gitops.delonix.io/v1alpha1\nkind: GitOpsSource\nmetadata:\n  name: cfgs\nspec:\n  source:\n    url: file:///srv/repo.git\n    path: env/prod\n  stack: cfgs\n---\napiVersion: compute.delonix.io/v1alpha1\nkind: Container\nmetadata:\n  name: g1-probe\nspec:\n  image: alpine\n  network: g1-no-such-network\n",
        )
        .unwrap();
        let docs = manifest::load(&file).unwrap();
        let code_of = |r: Result<()>| r.unwrap_err().number();
        assert_eq!(
            code_of(apply_docs(
                &docs,
                &file,
                Some("cfgs"),
                Vec::new(),
                Vec::new(),
                true,
                None,
                super::super::gitops::Applier::Operator,
                None,
            )),
            1601
        );
        assert_eq!(
            code_of(plan_cmd(
                Some(file.clone()),
                Some("cfgs".into()),
                super::super::output::OutputFormat::Table,
                false,
                false,
                false,
            )),
            1601
        );
        assert_eq!(
            code_of(prune_cmd(Some(file.clone()), Some("cfgs".into()), true)),
            1601
        );
        // `validate` has no --name: the stack is the directory's. A source
        // targeting it is an issue line with the apply's code.
        let dir = tmp.path().join("cfgs");
        std::fs::create_dir(&dir).unwrap();
        let in_dir = dir.join("delonix-manifest.yaml");
        std::fs::write(
            &in_dir,
            "apiVersion: gitops.delonix.io/v1alpha1\nkind: GitOpsSource\nmetadata:\n  name: src\nspec:\n  source:\n    url: file:///srv/repo.git\n    path: env/prod\n  stack: cfgs\n",
        )
        .unwrap();
        let e = validate(Some(in_dir), false).unwrap_err();
        assert!(e.to_string().contains("GitOpsSource"), "{e}");
    }

    /// ADR-0120 D4, at the level the rule actually lives: `blocked_changes`
    /// reads `KindFacts::replace_loss`, so every Kind can be checked here without
    /// a real volume, a real container or a real VM. The live proofs are in the
    /// ADR (measurements 7, 8 and 10); what this pins is the DECISION, for all
    /// four declared losses at once and for a Kind that declares none.
    ///
    /// Each case asserts on the line that NAMES the resource, never on a
    /// substring of the joined output: another resource's refusal must not be
    /// able to satisfy an assertion about this one.
    #[test]
    fn replace_all_does_not_authorise_a_loss_no_manifest_can_rebuild() {
        for (kind, name, what) in [
            ("Volume", "data", "the data in a volume"),
            ("VirtualMachine", "db", "a VM's disk"),
            ("SystemContainer", "reg", "a container's volume"),
        ] {
            let plan = vec![with_action(a_change(kind, name), Action::Replace)];
            let key = format!("{kind}/{name}");

            // `all` is not enough, and says why.
            assert!(
                refuse_unallowed(&plan, &["all".into()], &[]).is_err(),
                "{key}: `--replace all` authorised destroying {what}"
            );
            let lines = blocked_changes(&plan, &["all".into()], &[]);
            let line = lines
                .iter()
                .find(|l| l.contains(&key))
                .unwrap_or_else(|| panic!("{key}: the refusal does not name it: {lines:?}"));
            assert!(
                line.contains(&format!("--replace {key}")),
                "{key}: the refusal must name the flag that works: {line}"
            );
            assert!(
                line.contains(&format!("does not authorise destroying {what}")),
                "{key}: the refusal must say what was lost: {line}"
            );
            // And it must NOT offer the flag it just refused.
            assert!(
                !line.contains("or `--replace all`"),
                "{key}: the refusal offers the flag it refused: {line}"
            );

            // Naming it works. This is the whole point of the rule: the act stays
            // available, it just stops being authorised by a flag that names nothing.
            refuse_unallowed(&plan, std::slice::from_ref(&key), &[]).unwrap();
            assert!(
                blocked_changes(&plan, std::slice::from_ref(&key), &[]).is_empty(),
                "{key}: naming it left a refusal standing"
            );
        }

        // A Snapshot is the fourth entry and keeps D2's narrower rule: the loss is
        // declared `WhenPlanned`, so a Replace with NO reason is still covered by
        // `all`. Today the planner cannot produce one (every Snapshot Replace is a
        // re-point), which is exactly why the column spells the condition instead
        // of hard-coding today's answer.
        let no_reason = vec![with_action(a_change("Snapshot", "bk"), Action::Replace)];
        refuse_unallowed(&no_reason, &["all".into()], &[]).unwrap();

        // And a Kind whose recreate rebuilds from its document: `all` still works,
        // which is the half of D2's argument that survives D4.
        let rebuilds = vec![with_action(a_change("Network", "net0"), Action::Replace)];
        refuse_unallowed(&rebuilds, &["all".into()], &[]).unwrap();
        let lines = blocked_changes(&rebuilds, &[], &[]).join("\n");
        assert!(
            lines.contains("or `--replace all`"),
            "a Kind that rebuilds must still be offered the blanket flag: {lines}"
        );
    }

    /// ADR-0012: downtime is authorised as explicitly as data loss. A Reboot
    /// is refused without `--reboot`, named or `all`, and `--replace` does
    /// NOT authorise it (that flag is about the disk).
    #[test]
    fn a_reboot_is_refused_without_its_own_flag() {
        let mut c = with_action(a_change("VirtualMachine", "db"), Action::Reboot);
        c.reboot_fields = vec!["vcpus".into()];
        let plan = vec![c];
        assert!(refuse_unallowed(&plan, &[], &[]).is_err());
        let lines = blocked_changes(&plan, &[], &[]).join("\n");
        assert!(lines.contains("--reboot VirtualMachine/db"), "{lines}");
        assert!(lines.contains("vcpus"), "names what reboots: {lines}");
        assert!(refuse_unallowed(&plan, &["all".into()], &[]).is_err());
        refuse_unallowed(&plan, &[], &["VirtualMachine/db".into()]).unwrap();
        refuse_unallowed(&plan, &[], &["all".into()]).unwrap();
        refuse_unallowed(&plan, &[], &["db".into()]).unwrap();
        assert!(refuse_unallowed(&plan, &[], &["VirtualMachine/other".into()]).is_err());
    }

    /// `--replace` naming a resource the plan reboots asks for MORE (the disk
    /// too): the explicit recreate wins, and nothing claims it still reboots.
    #[test]
    fn a_named_replace_promotes_a_reboot_to_a_recreate() {
        let mut c = with_action(a_change("VirtualMachine", "db"), Action::Reboot);
        c.reboot_fields = vec!["vcpus".into()];
        let out = promote_named_replaces(vec![c], &["VirtualMachine/db".into()]).unwrap();
        assert_eq!(out[0].action, Action::Replace);
        assert!(out[0].reboot_fields.is_empty());
    }

    #[test]
    fn a_reboot_token_has_the_replace_shapes() {
        for ok in ["all", "VirtualMachine/db", "db"] {
            assert!(reboot_token_shape_ok(ok), "{ok}");
        }
        for bad in ["", "a/b/c", "/db", "vm/"] {
            assert!(!reboot_token_shape_ok(bad), "{bad}");
        }
    }

    /// The line a conflict prints does not carry the holder's stack name
    /// (ADR-0022). The engine keeps one registry per node for the network
    /// Kinds, so a platform running one stack per tenant over it would show
    /// tenant B the name tenant A chose; what B has to do is pick another name.
    ///
    /// The probe name cannot appear by accident: the sentence ends in «another
    /// stack», so a name like `other` would be a substring of the very message
    /// that fixed the leak.
    #[test]
    fn a_conflict_does_not_name_the_stack_that_holds_it() {
        let mut c = with_action(a_change("Network", "web"), Action::Conflict);
        c.owner = Some("pilha-alheia".into());
        c.reason = Some("the name is taken by another stack".into());
        let line = explain(&c).expect("a conflict explains itself");
        assert!(
            !line.contains("pilha-alheia"),
            "the plan names the other tenant's stack: {line}"
        );
        // And it still says enough to act on: the name, not the holder.
        assert_eq!(line, "the name is taken by another stack");
        // The structured field keeps it, for the caller that owns both sides.
        assert_eq!(c.owner.as_deref(), Some("pilha-alheia"));
    }

    /// A conflict with no owner is the provider-held one, and that reason IS
    /// printed as it stands — the arm above must not swallow it.
    #[test]
    fn a_provider_held_conflict_keeps_its_own_reason() {
        let mut c = with_action(a_change("VirtualMachine", "db"), Action::Conflict);
        c.owner = None;
        c.reason = Some("exists only in the provider".into());
        assert_eq!(explain(&c).as_deref(), Some("exists only in the provider"));
    }

    /// The plan says what a reboot is, in words, never a bare symbol.
    #[test]
    fn explain_names_the_reboot_fields() {
        let mut c = with_action(a_change("VirtualMachine", "db"), Action::Reboot);
        c.reboot_fields = vec!["vcpus".into(), "memory".into()];
        assert_eq!(
            explain(&c).as_deref(),
            Some("converges by a stop and a start, the disk kept: vcpus, memory")
        );
    }

    /// 2026-10-02: `env` changed on a running container, the plan said `=` and
    /// told the operator to `--replace Container/<name>`, and that apply
    /// recreated nothing — the flag only authorised a `Replace` the plan had
    /// already proposed. Naming the resource now IS the diff, and the rest of
    /// the stack is left exactly as the plan decided.
    #[test]
    fn a_named_replace_recreates_a_resource_the_plan_left_alone() {
        let plan = vec![
            with_action(a_change("Container", "web"), Action::NoOp),
            with_action(a_change("Container", "db"), Action::NoOp),
            with_action(a_change("Volume", "web"), Action::NoOp),
        ];
        let replace = vec!["Container/web".to_string()];
        let out = promote_named_replaces(plan, &replace).unwrap();
        assert_eq!(out[0].action, Action::Replace, "the named one is recreated");
        assert_eq!(out[1].action, Action::NoOp, "another container is not");
        assert_eq!(
            out[2].action,
            Action::NoOp,
            "nor another Kind of the same name"
        );
        // And the gate that follows lets it through: the same flag that asked
        // for the recreate is what authorises it.
        refuse_unallowed(&out, &replace, &[]).unwrap();
        assert_eq!(
            explain(&out[0]).as_deref(),
            Some("recreate requested with `--replace`")
        );
    }

    /// The recreate applies the whole spec, and the apply prints the plan's
    /// conditions at its END — so «not applied to the existing container» on
    /// a promoted change would be false by the time anyone read it.
    #[test]
    fn a_named_replace_drops_the_fields_not_compared_warning() {
        let mut c = with_action(a_change("Container", "web"), Action::NoOp);
        c.conditions = vec![
            super::super::conditions::Condition::bad("Converged", "FieldsNotCompared", "env"),
            super::super::conditions::Condition::bad("Mounted", "NfsHelperMissing", "nfs"),
        ];
        let out = promote_named_replaces(vec![c], &["Container/web".to_string()]).unwrap();
        let reasons: Vec<_> = out[0].conditions.iter().map(|x| x.reason).collect();
        assert_eq!(reasons, ["NfsHelperMissing"], "only the moot one goes");
    }

    #[test]
    fn a_named_replace_accepts_every_spelling_and_promotes_update_and_adopt() {
        for (tok, from) in [
            ("container/web", Action::NoOp),
            ("containers/web", Action::Update),
            ("Container/web", Action::Adopt),
        ] {
            let out = promote_named_replaces(
                vec![with_action(a_change("Container", "web"), from)],
                &[tok.to_string()],
            )
            .unwrap();
            assert_eq!(out[0].action, Action::Replace, "{tok} from {from:?}");
        }
    }

    /// `all` authorises what the plan proposes — making it recreate every
    /// resource would turn a permission into a demolition. A bare name can be
    /// a container AND a volume, and a forced volume recreate loses data.
    #[test]
    fn all_and_a_bare_name_never_force_a_recreate() {
        for tok in ["all", "web"] {
            let out = promote_named_replaces(
                vec![with_action(a_change("Container", "web"), Action::NoOp)],
                &[tok.to_string()],
            )
            .unwrap();
            assert_eq!(out[0].action, Action::NoOp, "{tok} must not force");
        }
    }

    /// What the plan already decided stays decided; a conflict is still
    /// refused by `refuse_unallowed`, whatever was named.
    #[test]
    fn a_named_replace_leaves_create_delete_and_conflict_alone() {
        let r = vec!["Container/web".to_string()];
        for a in [Action::Create, Action::Delete, Action::Conflict] {
            let out =
                promote_named_replaces(vec![with_action(a_change("Container", "web"), a)], &r)
                    .unwrap();
            assert_eq!(out[0].action, a);
        }
        let out = promote_named_replaces(
            vec![with_action(a_change("Container", "web"), Action::Conflict)],
            &r,
        )
        .unwrap();
        assert!(refuse_unallowed(&out, &r, &[]).is_err());
    }

    /// A resource another stack owns is a conflict, whatever its Kind, and the
    /// refusal exits with the conflict class (5) under its own number — not the
    /// generic «invalid argument» (rc 1, DX-1000) it used to answer with, which
    /// told a script to fix an argument when no argument was wrong.
    #[test]
    fn a_conflict_refuses_with_the_conflict_class_for_every_kind() {
        for kind in ["Container", "Network", "Volume", "VirtualMachine"] {
            let mut c = with_action(a_change(kind, "x"), Action::Conflict);
            c.owner = Some("stk".into());
            let e = refuse_unallowed(&[c], &["all".into()], &["all".into()]).unwrap_err();
            assert_eq!(e.number(), 5601, "{kind}: {e}");
            assert_eq!(delonix_model::exitcode::for_error(&e), 5, "{kind}: {e}");
        }
    }

    /// A conflict next to a recreate nobody authorised still answers as a
    /// conflict: passing `--replace` would not unblock it, so «invalid
    /// argument» would send the operator after the wrong flag.
    #[test]
    fn a_conflict_outranks_a_missing_replace() {
        let changes = vec![
            with_action(a_change("Container", "web"), Action::Conflict),
            a_change("Container", "db"),
        ];
        let e = refuse_unallowed(&changes, &[], &[]).unwrap_err();
        assert_eq!(e.number(), 5601);
    }

    /// `plan --detailed-exitcode` on a plan whose only entry is a conflict: the
    /// conflict carries `changed: false`, so this used to answer 0 — a drift
    /// gate read «clean» a plan `stack apply` refuses with exit 5.
    #[test]
    fn a_detailed_plan_with_a_conflict_exits_with_the_conflict_class() {
        for kind in ["Container", "Network", "Volume", "VirtualMachine"] {
            let mut c = with_action(a_change(kind, "x"), Action::Conflict);
            c.changed = false;
            c.owner = Some("stk".into());
            let e = detailed_exit(&[c]).unwrap_err();
            assert_eq!(e.number(), 5601, "{kind}: {e}");
            assert_eq!(delonix_model::exitcode::for_error(&e), 5, "{kind}: {e}");
        }
    }

    /// A conflict next to real changes is still 5, not 2: the apply would
    /// refuse the whole plan, so «there are changes to apply» would be false.
    #[test]
    fn a_detailed_plan_conflict_outranks_changes() {
        let mut changed = with_action(a_change("Container", "db"), Action::Update);
        changed.changed = true;
        let changes = vec![
            with_action(a_change("Container", "web"), Action::Conflict),
            changed,
        ];
        assert_eq!(detailed_exit(&changes).unwrap_err().number(), 5601);
    }

    /// Without a conflict the `terraform` contract is untouched: 2 with a
    /// change, 0 (None) without one.
    #[test]
    fn an_uncompared_field_that_changed_is_drift_and_an_unverifiable_one_is_not() {
        use super::super::conditions::Condition;
        let mut c = with_action(a_change("Container", "web"), Action::NoOp);
        c.changed = false;
        c.conditions = vec![Condition::bad("Converged", "FieldsUnverifiable", "env")];
        assert_eq!(detailed_exit(std::slice::from_ref(&c)).unwrap(), None);
        c.conditions = vec![Condition::bad(
            "Converged",
            super::super::conditions::FIELDS_CHANGED,
            "env",
        )];
        assert_eq!(detailed_exit(&[c]).unwrap(), Some(2));
    }

    #[test]
    fn a_detailed_plan_without_a_conflict_keeps_two_and_zero() {
        let mut changed = with_action(a_change("Container", "db"), Action::Update);
        changed.changed = true;
        assert_eq!(detailed_exit(&[changed]).unwrap(), Some(2));
        let mut noop = with_action(a_change("Container", "db"), Action::NoOp);
        noop.changed = false;
        assert_eq!(detailed_exit(&[noop]).unwrap(), None);
        assert_eq!(detailed_exit(&[]).unwrap(), None);
    }

    fn a_delete(name: &str) -> Change {
        let mut c = with_action(a_change("Volume", name), Action::Delete);
        c.changed = Action::Delete.is_change();
        c.reason = Some("no longer declared in the manifest".into());
        c
    }

    /// A resource that left the manifest, planned WITHOUT `--prune`: the apply
    /// keeps it, so it does not count — a drift gate used to answer 2 for ever.
    #[test]
    fn without_prune_a_delete_is_kept_and_the_detailed_plan_is_clean() {
        let out = mark_unpruned(vec![a_delete("old")], false);
        assert_eq!(out[0].action, Action::Delete, "still listed");
        assert!(!out[0].changed);
        assert!(out[0].reason.as_deref().unwrap().contains("--prune"));
        assert_eq!(detailed_exit(&out).unwrap(), None);
    }

    /// `--prune` plans what `apply --prune` does: the removal is a change.
    #[test]
    fn with_prune_a_delete_is_a_change() {
        let out = mark_unpruned(vec![a_delete("old")], true);
        assert!(out[0].changed);
        assert_eq!(
            out[0].reason.as_deref(),
            Some("no longer declared in the manifest")
        );
        assert_eq!(detailed_exit(&out).unwrap(), Some(2));
    }

    /// Only the `Delete` is kept: a real change next to it still answers 2,
    /// and a conflict still answers 5.
    #[test]
    fn without_prune_other_changes_still_count() {
        let mut upd = with_action(a_change("Container", "db"), Action::Update);
        upd.changed = true;
        let out = mark_unpruned(vec![a_delete("old"), upd], false);
        assert!(out[1].changed);
        assert_eq!(detailed_exit(&out).unwrap(), Some(2));
        let out = mark_unpruned(
            vec![
                a_delete("old"),
                with_action(a_change("Volume", "x"), Action::Conflict),
            ],
            false,
        );
        assert_eq!(detailed_exit(&out).unwrap_err().number(), 5601);
    }

    /// The digest `apply --plan-digest` checks is the same whether or not the
    /// plan was asked to prune — or a plan without `--prune` would make the
    /// apply refuse it as stale.
    #[test]
    fn marking_a_delete_kept_does_not_change_its_plan_digest() {
        let before = change_digest(&a_delete("old"));
        let kept = mark_unpruned(vec![a_delete("old")], false);
        assert_eq!(change_digest(&kept[0]), before);
    }

    /// An apply WITHOUT `--prune` whose only «change» is a resource that left
    /// the manifest asks for nothing: no revision, and the counts say `kept`.
    /// It used to write a revision with `delete` on every run — three re-applies
    /// took a stack from 2 revisions to 5, all «delete», nothing removed.
    #[test]
    fn an_apply_that_keeps_what_left_the_manifest_records_no_revision() {
        let (asked, counts) = revision_of(&[a_delete("old")], false);
        assert!(!asked);
        assert_eq!(counts.get("kept"), Some(&1));
        assert_eq!(counts.get("delete"), None, "{counts:?}");
    }

    /// `--prune` removes it, so the revision is written and says `delete`.
    #[test]
    fn an_apply_with_prune_records_the_delete() {
        let (asked, counts) = revision_of(&[a_delete("old")], true);
        assert!(asked);
        assert_eq!(counts.get("delete"), Some(&1));
        assert_eq!(counts.get("kept"), None);
    }

    /// A real change next to a kept resource still writes a revision, and the
    /// revision names both for what they were.
    #[test]
    fn a_kept_resource_next_to_a_real_change_is_recorded_as_kept() {
        let mut upd = with_action(a_change("Container", "db"), Action::Update);
        upd.changed = true;
        let mut same = with_action(a_change("Volume", "v"), Action::NoOp);
        same.changed = false;
        let (asked, counts) = revision_of(&[a_delete("old"), upd, same], false);
        assert!(asked);
        assert_eq!(counts.get("kept"), Some(&1));
        assert_eq!(counts.get("update"), Some(&1));
        assert_eq!(counts.get("unchanged"), Some(&1));
        assert_eq!(counts.get("delete"), None);
    }

    /// `--replace Kind/name` on a resource with nothing to change destroys and
    /// recreates it, and the revision has to say so. The promoted `NoOp` kept
    /// `changed: false`, and the first version of `revision_of` recorded
    /// nothing for it (the cli-tester's finding on this very branch).
    #[test]
    fn a_named_replace_of_an_unchanged_resource_records_its_revision() {
        let mut same = with_action(a_change("Volume", "v"), Action::NoOp);
        same.changed = false;
        let out = promote_named_replaces(vec![same], &["Volume/v".to_string()]).unwrap();
        assert_eq!(out[0].action, Action::Replace);
        assert!(out[0].changed);
        for prune in [false, true] {
            let (asked, counts) = revision_of(&out, prune);
            assert!(asked, "prune={prune}");
            assert_eq!(counts.get("replace"), Some(&1));
        }
    }

    /// The revision predicate and `--detailed-exitcode` read the plan the same
    /// way, for every mix — the drift that produced the bug cannot come back.
    #[test]
    fn a_revision_is_written_exactly_when_the_detailed_plan_reports_changes() {
        let mut upd = with_action(a_change("Container", "db"), Action::Update);
        upd.changed = true;
        let mut same = with_action(a_change("Volume", "v"), Action::NoOp);
        same.changed = false;
        let mixes: Vec<Vec<Change>> = vec![
            vec![],
            vec![same.clone()],
            vec![a_delete("old")],
            vec![a_delete("old"), same.clone()],
            vec![a_delete("old"), upd.clone()],
            vec![upd.clone(), same.clone()],
            promote_named_replaces(vec![same.clone()], &["Volume/v".to_string()]).unwrap(),
        ];
        for prune in [false, true] {
            for m in &mixes {
                let (asked, _) = revision_of(m, prune);
                let reported = detailed_exit(&mark_unpruned(m.clone(), prune)).unwrap() == Some(2);
                assert_eq!(asked, reported, "prune={prune} {m:?}");
            }
        }
    }

    /// Without a conflict, a missing `--replace` stays what it was.
    #[test]
    fn a_missing_replace_alone_keeps_the_invalid_argument_class() {
        let e = refuse_unallowed(&[a_change("Container", "db")], &[], &[]).unwrap_err();
        assert_eq!(e.number(), 1000);
        assert_eq!(delonix_model::exitcode::for_error(&e), 1);
    }

    /// A flag that reads as obeyed and changes nothing is the defect itself —
    /// so a Kind that cannot be recreated is refused, never ignored.
    #[test]
    fn a_named_replace_that_cannot_recreate_is_refused_not_ignored() {
        let ensure_present = promote_named_replaces(
            vec![with_action(a_change("Secret", "s"), Action::NotConverged)],
            &["Secret/s".to_string()],
        );
        assert!(ensure_present.is_err());
        let no_teardown = promote_named_replaces(
            vec![with_action(a_change(k::IMAGE, "alpine"), Action::NoOp)],
            &[format!("{}/alpine", k::IMAGE)],
        );
        let err = no_teardown.unwrap_err().to_string();
        assert!(err.contains("content-addressed"), "{err}");
    }

    use super::*;

    /// Parses multi-doc YAML to `Vec<ManifestDoc>` via the same real `load`
    /// (so the canonicalization/apiVersion rules hold in the tests).
    fn docs(yaml: &str) -> Vec<manifest::ManifestDoc> {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("stack.yaml");
        std::fs::write(&p, yaml).unwrap();
        manifest::load_lenient(&p).unwrap()
    }

    fn check(yaml: &str) -> Vec<String> {
        // Nothing "existing" on the machine — the test sees only what the manifest declares.
        validate_graph_with(&docs(yaml), &[], &[], &[], &[])
    }

    /// An [`ExistingWorkload`] (a record already on the machine) for the tests
    /// that exercise ambiguity and live-label matching.
    fn ew(name: &str, namespace: &str, labels: &[(&str, &str)]) -> ExistingWorkload {
        ExistingWorkload {
            name: name.to_string(),
            namespace: namespace.to_string(),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    /// A `scope: systemcontainer` policy names a system container, declared in
    /// the manifest or registered; a Container of that name is not one.
    #[test]
    fn a_systemcontainer_scope_names_a_system_container() {
        let yaml = r#"
apiVersion: compute.delonix.io/v1alpha1
kind: SystemContainer
metadata: {name: tools}
spec: {image: alpine:3.20}
---
apiVersion: networking.delonix.io/v1alpha1
kind: NetworkPolicy
metadata: {name: p1}
spec: {target: tools, direction: ingress, scope: systemcontainer}
---
apiVersion: networking.delonix.io/v1alpha1
kind: NetworkPolicy
metadata: {name: p2}
spec: {target: other, direction: ingress, scope: systemcontainer}
"#;
        let issues = validate_graph_full(
            &docs(yaml),
            &[],
            &[],
            &[ew("other", "default", &[])],
            &[],
            &[],
            &[],
        )
        .0;
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("'other'"), "{issues:?}");
        let issues = validate_graph_full(&docs(yaml), &[], &[], &[], &[], &[], &["other".into()]).0;
        assert!(issues.is_empty(), "{issues:?}");
    }

    /// The Stack groups added from the Kind table are checked against each other
    /// the way top-level documents are: validation runs on the EXPANDED list, so
    /// a reference from one group to another is resolved wherever it is written.
    /// These pin that for the groups that could not be written inside a Stack
    /// before, and for the Pod, which had no reference check at all.
    #[test]
    fn a_stack_with_every_reference_resolved_validates() {
        let issues = check(
            "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  networks:
    - { name: front, spec: { driver: bridge } }
    - { name: back, spec: { driver: bridge } }
  networkRoutes:
    - { name: r, spec: { from: front, to: back } }
  containers:
    - { name: web, labels: { app: web }, spec: { image: nginx, network: front } }
  pods:
    - { name: worker, spec: { network: back, containers: [{ name: a, image: nginx }] } }
  services:
    - { name: svc, spec: { selector: { matchLabels: { app: web } }, port: 80 } }
  networkAccessRules:
    - { name: allow-web, spec: { target: web, direction: ingress, port: '80' } }
",
        );
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn a_route_between_networks_the_stack_does_not_declare_is_refused() {
        let issues = check(
            "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  networks:
    - { name: front, spec: { driver: bridge } }
  networkRoutes:
    - { name: r, spec: { from: front, to: missing } }
",
        );
        assert!(issues.iter().any(|i| i.contains("'missing'")), "{issues:?}");
    }

    #[test]
    fn a_rule_aimed_at_a_container_the_stack_does_not_declare_is_refused() {
        let issues = check(
            "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  containers:
    - { name: web, spec: { image: nginx } }
  networkAccessRules:
    - { name: r, spec: { target: ghost, direction: ingress, port: '80' } }
",
        );
        assert!(issues.iter().any(|i| i.contains("'ghost'")), "{issues:?}");
    }

    #[test]
    fn a_pod_on_an_undeclared_network_is_refused() {
        let issues = check(
            "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  pods:
    - { name: p, spec: { network: nowhere, containers: [{ name: a, image: nginx }] } }
",
        );
        assert!(issues.iter().any(|i| i.contains("nowhere")), "{issues:?}");
    }

    /// A `Service` whose non-empty selector matches a workload DECLARED in the
    /// same manifest validates — the selector is checked against the workload's
    /// labels with the same `matches_labels` the DNS index uses, in the Service's
    /// namespace.
    #[test]
    fn a_service_matching_a_declared_workload_validates() {
        let issues = check(
            "\
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: web, namespace: prod, labels: { app: web } }
spec: { image: nginx }
---
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  services:
    - { name: svc, spec: { selector: { matchLabels: { app: web } }, port: 80 } }
",
        );
        assert!(issues.is_empty(), "{issues:?}");
    }

    /// A `Service` whose non-empty selector matches NEITHER what is declared nor
    /// what runs is an ADVISORY, never a refusal: the apply must go through.
    /// Applying the Service BEFORE its workloads is the normal order for a
    /// GitOpsSource pass and for a later scale-up, and ADR-0066 has the VIP
    /// answer an RST while no backend is ready — so «nothing answers it yet» is
    /// a state the engine supports, not a broken manifest. It is still said.
    #[test]
    fn a_service_matching_no_workload_is_an_advisory_and_not_a_refusal() {
        let yaml = "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  services:
    - { name: svc, spec: { selector: { matchLabels: { app: later } }, port: 80 } }
";
        let (issues, advisories) = validate_graph_full(&docs(yaml), &[], &[], &[], &[], &[], &[]);
        assert!(issues.is_empty(), "o apply tem de passar: {issues:?}");
        assert_eq!(advisories.len(), 1, "{advisories:?}");
        assert!(
            advisories[0].contains("matches no declared or existing workload"),
            "{advisories:?}"
        );
    }

    /// The honesty the advisory above hinges on: a selector that matches a
    /// LIVE-but-undeclared workload (in the Service's namespace) must say
    /// NOTHING — the Service resolves against it at apply. No false advisory
    /// against the running machine.
    #[test]
    fn a_service_matching_a_live_workload_says_nothing() {
        let yaml = "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  services:
    - { name: svc, spec: { selector: { matchLabels: { app: web } }, port: 80 } }
";
        // Nothing declared matches, but a live container in `prod` is labelled `app: web`.
        let issues = validate_graph_full(
            &docs(yaml),
            &[],
            &[],
            &[ew("web", "prod", &[("app", "web")])],
            &[],
            &[],
            &[],
        )
        .1;
        assert!(issues.is_empty(), "{issues:?}");
        // A live container with the label in ANOTHER namespace does not rescue it:
        // the Service selects namespace-scoped, so this one still gets the advisory.
        let other_ns = validate_graph_full(
            &docs(yaml),
            &[],
            &[],
            &[ew("web", "staging", &[("app", "web")])],
            &[],
            &[],
            &[],
        )
        .1;
        assert_eq!(other_ns.len(), 1, "{other_ns:?}");
        assert!(
            other_ns[0].contains("matches no declared or existing workload"),
            "{other_ns:?}"
        );
    }

    /// A BARE workload reference that matches records ALREADY on the machine in
    /// more than one namespace is the `AmbiguousContainer` a bare `Store::load`
    /// raises — `validate` refuses it here, before `apply` fails halfway, naming
    /// the `<ns>/<name>` candidates to qualify with. A single namespace resolves.
    #[test]
    fn a_bare_reference_matching_two_namespaces_is_ambiguous() {
        let yaml = "\
apiVersion: networking.delonix.io/v1beta1
kind: NetworkAccessRule
metadata: { name: allow }
spec: { target: web, direction: ingress, port: '80' }
";
        // `web` runs in both `prod` and `staging`: a bare `target: web` is ambiguous.
        let issues = validate_graph_full(
            &docs(yaml),
            &[],
            &[],
            &[ew("web", "prod", &[]), ew("web", "staging", &[])],
            &[],
            &[],
            &[],
        )
        .0;
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("ambiguous"), "{issues:?}");
        assert!(issues[0].contains("prod/web"), "{issues:?}");
        assert!(issues[0].contains("staging/web"), "{issues:?}");
        // The same `web` in a SINGLE namespace resolves — no ambiguity.
        let one = validate_graph_full(
            &docs(yaml),
            &[],
            &[],
            &[ew("web", "prod", &[])],
            &[],
            &[],
            &[],
        )
        .0;
        assert!(one.is_empty(), "{one:?}");
    }

    /// The other half of the rule above: an EMPTY `matchLabels` can never select
    /// anything (`matches_labels` is false on an empty set), so the Service is
    /// permanently dead. It is the one case `apply` already calls a mistake, and
    /// before this arm existed `stack validate` said OK to it.
    #[test]
    fn a_service_with_an_empty_selector_is_refused() {
        let issues = check(
            "\
apiVersion: core.delonix.io/v1alpha1
kind: Stack
metadata: { name: s, namespace: prod }
spec:
  services:
    - { name: svc, spec: { selector: { matchLabels: {} }, port: 80 } }
",
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].contains("selector.matchLabels is empty"),
            "{issues:?}"
        );
    }

    /// A workload reference may name its target the way `apply` does through
    /// `Store::load`: `<namespace>/<name>`. The graph used to test bare-name
    /// containment only, so a `target: prod/web` — which an apply resolves — was
    /// refused as «not a declared or existing Container». Both the qualified form
    /// and the bare name resolve to the one declared workload.
    #[test]
    fn a_qualified_workload_reference_resolves() {
        let qualified = check(
            "\
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: web, namespace: prod }
spec: { image: nginx }
---
apiVersion: networking.delonix.io/v1beta1
kind: NetworkAccessRule
metadata: { name: allow }
spec: { target: prod/web, direction: ingress, port: '80' }
",
        );
        assert!(qualified.is_empty(), "qualified: {qualified:?}");

        let bare = check(
            "\
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: web, namespace: prod }
spec: { image: nginx }
---
apiVersion: networking.delonix.io/v1beta1
kind: NetworkAccessRule
metadata: { name: allow }
spec: { target: web, direction: ingress, port: '80' }
",
        );
        assert!(bare.is_empty(), "bare: {bare:?}");
    }

    /// The qualified form is honest about the namespace: `other/web`, when the
    /// only `web` is declared in `prod`, is the `NotFound` `Store::load` returns —
    /// not a silent match. This is what keeps the qualified form from becoming a
    /// way to name any workload regardless of namespace.
    #[test]
    fn a_qualified_reference_to_another_namespace_is_unresolved() {
        let issues = check(
            "\
apiVersion: compute.delonix.io/v1beta1
kind: Container
metadata: { name: web, namespace: prod }
spec: { image: nginx }
---
apiVersion: networking.delonix.io/v1beta1
kind: NetworkAccessRule
metadata: { name: allow }
spec: { target: other/web, direction: ingress, port: '80' }
",
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("other/web"), "{issues:?}");
    }

    #[test]
    fn healthy_graph_has_no_problems() {
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Network
metadata: { name: appnet }
spec: { driver: bridge }
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: data }
spec: {}
---
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: nginx, network: appnet, volumes: [\"data:/var\", \"/host/x:/y:ro\"] }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: web-in }
spec: { direction: ingress, target: web }
",
        );
        assert!(
            issues.is_empty(),
            "expected a healthy graph, got: {issues:?}"
        );
    }

    #[test]
    fn undeclared_network_is_flagged() {
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: nginx, network: fantasma }
",
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("network 'fantasma'"), "{issues:?}");
    }

    #[test]
    fn network_builtins_are_not_references() {
        // host/none (container) and bridge (vm) are not a kind: Network.
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Container
metadata: { name: c1 }
spec: { image: nginx, network: host }
---
apiVersion: delonix.io/v1
kind: VirtualMachine
metadata: { name: v1 }
spec: { disk: d, network: bridge }
",
        );
        assert!(issues.is_empty(), "{issues:?}");
    }

    /// A VM's own default network, written out. It is not a `kind: Network` and
    /// is always there — and only a VM takes it by name.
    #[test]
    fn a_vm_may_spell_its_default_network_and_a_container_may_not() {
        let doc = |kind: &str, spec: &str| {
            check(&format!(
                "apiVersion: delonix.io/v1\nkind: {kind}\nmetadata: {{ name: x }}\nspec: {{ {spec}, network: {} }}\n",
                crate::cmd::vm::default_network()
            ))
        };
        let vm = doc("VirtualMachine", "disk: d");
        assert!(vm.is_empty(), "{vm:?}");
        let container = doc("Container", "image: nginx");
        assert_eq!(container.len(), 1, "{container:?}");
        assert!(container[0].contains("network 'ingress'"), "{container:?}");
    }

    #[test]
    fn undeclared_named_volume_is_flagged_but_bind_mount_is_not() {
        // `/host/ok` (absolute) and `./relative` (relative) are the TWO forms
        // of bind mount `delonix_volume::VolumeStore::resolve_spec_in`
        // recognizes (`named = !starts_with('/') && !starts_with('.')`) — a
        // validator that only excluded the first one flagged
        // `./addons:/mnt/extra-addons` as an undeclared named volume, even
        // though the real `stack apply` mounts it with no error at all.
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: nginx, volumes: [\"semvolume:/x\", \"/host/ok:/y\", \"./addons:/z\"] }
",
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("volume 'semvolume'"), "{issues:?}");
    }

    #[test]
    fn firewallpolicy_validates_target_like_ingress_egress() {
        // FirewallPolicy resolves the target the same way (scope-aware) as Ingress/Egress.
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Container
metadata: { name: dbapp }
spec: { image: postgres }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: ok }
spec: { direction: ingress, target: dbapp }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: bad }
spec: { direction: egress, target: fantasma }
",
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("target 'fantasma'"), "{issues:?}");
    }

    #[test]
    fn firewallpolicy_direction_and_incompatible_scope_caught_in_validate() {
        // invalid direction.
        let i = check(
            "apiVersion: delonix.io/v1\nkind: NetworkPolicy\nmetadata: { name: a }\nspec: { direction: sideways, target: x }\n",
        );
        assert!(
            i.iter().any(|s| s.contains("direction is required")),
            "{i:?}"
        );
        // ingress + scope: network is incompatible (egress only) — caught BEFORE the apply.
        let i = check(
            "\
apiVersion: delonix.io/v1
kind: Network
metadata: { name: n }
spec: { driver: bridge }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: b }
spec: { direction: ingress, scope: network, target: n }
",
        );
        assert!(
            i.iter()
                .any(|s| s.contains("scope: network is only supported with direction: egress")),
            "{i:?}"
        );
    }

    #[test]
    fn egress_scope_network_validates_target_against_networks() {
        // scope: network → the target must be a Network (not a container).
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Network
metadata: { name: prod-net }
spec: { driver: bridge }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: e1 }
spec: { direction: egress, scope: network, target: prod-net, defaultPolicy: deny }
---
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: e2 }
spec: { direction: egress, scope: network, target: rede-fantasma, defaultPolicy: deny }
",
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].contains("scope network") && issues[0].contains("rede-fantasma"),
            "{issues:?}"
        );
    }

    #[test]
    fn nonexistent_ingress_target_is_flagged() {
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: NetworkPolicy
metadata: { name: out }
spec: { direction: ingress, target: nao-existe }
",
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("target 'nao-existe'"), "{issues:?}");
    }

    /// ADR-0024: `target` names one workload, `selector` a set — and the three
    /// shapes that are not a policy.
    ///
    /// The case worth the test is the LAST one: a selector alone, with no
    /// target, has to be ACCEPTED. A validation that refused it would make the
    /// feature unreachable while every refusal test still passed.
    #[test]
    fn a_firewall_policy_names_a_target_or_a_selector_but_never_both_or_neither() {
        let doc = |extra: &str| {
            format!(
                "\
apiVersion: delonix.io/v1
kind: Container
metadata: {{ name: web }}
spec: {{ image: alpine, labels: {{ app: web }} }}
---
apiVersion: delonix.io/v1
kind: FirewallPolicy
metadata: {{ name: p }}
spec: {{ {extra}direction: ingress, defaultPolicy: deny, rules: [] }}
"
            )
        };

        let both = check(&doc(
            "target: web, selector: { matchLabels: { app: web } }, ",
        ));
        assert_eq!(both.len(), 1, "{both:?}");
        assert!(both[0].contains("both a target and a selector"), "{both:?}");

        let neither = check(&doc(""));
        assert_eq!(neither.len(), 1, "{neither:?}");
        assert!(
            neither[0].contains("neither a target nor a selector"),
            "{neither:?}"
        );

        let bad_scope = check(&doc(
            "scope: network, selector: { matchLabels: { app: web } }, ",
        ));
        assert!(
            bad_scope
                .iter()
                .any(|i| i.contains("only works with scope: container")),
            "{bad_scope:?}"
        );

        // A selector ALONE is a policy. This is the assertion the other three
        // cannot make.
        assert!(
            check(&doc("selector: { matchLabels: { app: web } }, ")).is_empty(),
            "a selector with no target is legal"
        );
        // And so is a bare target, exactly as before this ADR.
        assert!(
            check(&doc("target: web, ")).is_empty(),
            "a target with no selector is legal"
        );
    }

    #[test]
    fn duplicate_in_the_manifest_is_flagged() {
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: data }
spec: {}
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: data }
spec: {}
",
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("declared more than once"), "{issues:?}");
    }

    #[test]
    fn vm_volumes_object_style_validates_the_reference() {
        // `Vm.volumes` are objects {name, mountPath} — the ref must be resolved.
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: dados }
spec: { nfs: { server: h, share: /s } }
---
apiVersion: delonix.io/v1
kind: VirtualMachine
metadata: { name: v }
spec: { disk: d, volumes: [ { name: dados, mountPath: /mnt/d }, { name: fantasma, mountPath: /mnt/f } ] }
",
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("volume 'fantasma'"), "{issues:?}");
    }

    #[test]
    fn undeclared_secret_is_flagged_in_container_and_storage() {
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Secret
metadata: { name: creds }
spec: { stringData: { password: x } }
---
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: nginx, secret: [creds, ghost] }
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: nas }
spec: { nfs: { server: h, share: /s, passwordSecret: other-ghost } }
",
        );
        // `creds` resolves; `ghost` (container) and `other-ghost` (storage) do not.
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(
            issues.iter().any(|i| i.contains("secret 'ghost'")),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.contains("passwordSecret 'other-ghost'")),
            "{issues:?}"
        );
    }

    #[test]
    fn storage_passwordsecret_without_password_key_is_flagged() {
        // The Secret exists but declares only `token` (inline) — the mount would read `password`.
        let issues = check(
            "\
apiVersion: delonix.io/v1
kind: Secret
metadata: { name: creds }
spec: { stringData: { token: x } }
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: nas }
spec: { cifs: { server: h, share: /s, passwordSecret: creds } }
",
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].contains("does not declare the 'password' key"),
            "{issues:?}"
        );

        // With the `password` key present → no problems.
        let ok = check(
            "\
apiVersion: delonix.io/v1
kind: Secret
metadata: { name: creds }
spec: { stringData: { password: x } }
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: nas }
spec: { type: cifs, server: h, share: /s, passwordSecret: creds }
",
        );
        assert!(ok.is_empty(), "{ok:?}");

        // Secret via fromEnvFile → keys unknown at validation → does NOT
        // risk a false positive (even without knowing whether it has `password`).
        let unknown = check(
            "\
apiVersion: delonix.io/v1
kind: Secret
metadata: { name: creds }
spec: { fromEnvFile: ./x.env }
---
apiVersion: delonix.io/v1
kind: Volume
metadata: { name: nas }
spec: { type: cifs, server: h, share: /s, passwordSecret: creds }
",
        );
        assert!(unknown.is_empty(), "{unknown:?}");
    }

    #[test]
    fn resource_already_on_the_machine_resolves_the_reference() {
        let d = docs(
            "\
apiVersion: delonix.io/v1
kind: Container
metadata: { name: web }
spec: { image: nginx, network: prod-net }
",
        );
        // prod-net is not in the manifest, but exists on the machine → resolved.
        let issues = validate_graph_with(&d, &["prod-net".to_string()], &[], &[], &[]);
        assert!(issues.is_empty(), "{issues:?}");
    }

    /// The trap that `compose` actually shipped: `default_project_name`
    /// collapsed every project to `"default"` for a RELATIVE path, so a
    /// `down -v` in one project could delete another project's volume. And the
    /// test that should have caught it encoded the bug — it only ever passed
    /// ABSOLUTE paths, while the real invocation is always relative
    /// (`-f delonix-manifest.yaml`). So this one uses the relative form on
    /// purpose, which is the only form that proves anything.
    #[test]
    fn stack_name_comes_from_the_directory_even_with_a_relative_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("o-meu-projecto");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("delonix-manifest.yaml");
        std::fs::write(
            &file,
            "apiVersion: delonix.io/v1
kind: Volume
metadata: { name: v }
spec: {}
",
        )
        .unwrap();

        let orig = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let relative = super::stack_name(std::path::Path::new("delonix-manifest.yaml"), None);
        std::env::set_current_dir(orig).unwrap();
        assert_eq!(
            relative, "o-meu-projecto",
            "a relative path must not collapse to a shared default name"
        );

        // Absolute gives the same answer — the two forms must not disagree.
        assert_eq!(super::stack_name(&file, None), "o-meu-projecto");
        // `--name` always wins, and blank is treated as absent rather than as
        // an empty stack name that would own nothing.
        assert_eq!(super::stack_name(&file, Some("outro")), "outro");
        assert_eq!(super::stack_name(&file, Some("  ")), "o-meu-projecto");
    }

    /// A `kind: Stack` names the stack, and it has to be read from the RAW file:
    /// `manifest::load` expands a Stack into its children and the Stack document
    /// itself does not survive the load.
    #[test]
    fn a_kind_stack_gives_the_name_and_wins_over_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("m.yaml");
        std::fs::write(
            &file,
            "apiVersion: delonix.io/v1\nkind: Stack\nmetadata: { name: loja }\nspec:\n  volumes:\n    - name: v\n      spec: {}\n",
        )
        .unwrap();
        assert_eq!(super::stack_name(&file, None), "loja");
        // ...but an explicit `--name` still wins over it.
        assert_eq!(super::stack_name(&file, Some("x")), "x");
    }

    /// The exact apply order this engine has always had, written out as the
    /// parity oracle for the graph-derived sequence. `run_layers_inner` used to BE
    /// this list, hand-kept; now it is derived, and this is what it must still
    /// produce byte-for-byte.
    fn historical_apply_order() -> Vec<&'static str> {
        vec![
            k::RUNTIME_POLICY,
            k::SECRET,
            k::CONFIG,
            k::NETWORK,
            k::NETWORK_ROUTE,
            k::NETWORK_ZONE,
            k::STORAGE_POOL,
            k::VOLUME,
            k::OBJECT_STORAGE,
            k::IMAGE,
            k::APP,
            k::VM,
            k::SYSTEM_CONTAINER,
            k::CONTAINER,
            k::POD,
            k::SNAPSHOT,
            k::SERVICE,
            k::IPPOOL,
            k::IP_ADDRESS,
            k::FIREWALL_POLICY,
            k::NETWORK_ACCESS_RULE,
            k::NETWORK_GATEWAY,
            k::HTTP_ROUTE,
            k::GATEWAY,
            k::NODE,
            // ADR-0137, inserted BEFORE the pull source and not appended: a run
            // proposes to a `GitOpsSource`, so the thing proposed to is written
            // after the thing that proposes. Nothing else moves relative to
            // anything else — this Kind was simply not a step at all.
            k::PIPELINE,
            k::GITOPS_SOURCE,
            // ADR-0141, appended and never inserted: a row moved inside this
            // list changes the order live manifests are applied in, and a row at
            // the END cannot. A `ComputePlacement` makes no reference edge (its
            // `target.manifestRef` names a file, not a document of the manifest),
            // so nothing pulls it up and it pulls nothing down.
            k::COMPUTE_PLACEMENT,
        ]
    }

    /// With no references at all, the derived order is just the `LAYERS`
    /// declaration order — which has to be, byte-for-byte, the historical apply
    /// order. This is the snapshot that catches a `LAYERS` row moved by accident,
    /// and it pins the tie-break the whole parity argument rests on.
    #[test]
    fn the_derived_order_without_references_is_the_historical_one() {
        let derived = apply_order_for(&[]).expect("empty graph is acyclic");
        assert_eq!(derived, historical_apply_order());
        // The dispatch (`apply_layer`) and the icons are keyed off the same list.
        for kind in &derived {
            assert!(layer_index(kind).is_some(), "{kind} is not a layer");
            assert!(!layer_icon(kind).is_empty(), "{kind} has no icon");
        }
    }

    /// A layer that fails NAMES what the barrier left unattempted — and an empty
    /// Kind is not named, which is the assertion a «lists everything after the
    /// failure» implementation would fail.
    ///
    /// ADR-0134 O-F3. The order is taken from `apply_order_for`, so this test
    /// also pins that `Volume` really does come before `Container`: the tail it
    /// reports is the tail the apply would have run.
    #[test]
    fn a_stopped_apply_names_the_documents_it_did_not_reach_and_no_empty_kind() {
        let mk = |kind: &str, name: &str| -> super::manifest::ManifestDoc {
            serde_yaml::from_str(&format!(
                "apiVersion: delonix.io/v1\nkind: {kind}\nmetadata: {{ name: {name} }}\nspec: {{}}\n"
            ))
            .unwrap()
        };
        let docs = vec![
            mk(k::VOLUME, "data"),
            mk(k::VOLUME, "logs"),
            mk(k::CONTAINER, "web"),
        ];
        let order = apply_order_for(&docs).expect("acyclic");
        let vol = order
            .iter()
            .position(|k| *k == k::VOLUME)
            .expect("Volume is a layer");

        // The Volume layer failed: its own row is NOT reported (it was
        // attempted), the Container after it is, and the two dozen Kinds with
        // nothing declared stay silent.
        let left = unattempted_of(&order[vol + 1..], &docs);
        assert_eq!(
            left,
            vec![(k::CONTAINER.to_string(), vec!["web".to_string()])],
            "{left:?}"
        );

        // The first layer failing leaves BOTH Kinds unattempted, Volume's two
        // documents in document order — not sorted, not deduplicated.
        let all = unattempted_of(&order[..], &docs);
        assert_eq!(
            all,
            vec![
                (
                    k::VOLUME.to_string(),
                    vec!["data".to_string(), "logs".to_string()]
                ),
                (k::CONTAINER.to_string(), vec!["web".to_string()]),
            ],
            "{all:?}"
        );

        // The last layer with work failing has nothing to report, so the warning
        // never fires on an ordinary failure of the final row.
        let con = order
            .iter()
            .position(|k| *k == k::CONTAINER)
            .expect("Container is a layer");
        assert!(unattempted_of(&order[con + 1..], &docs).is_empty());
    }

    /// An `Ingress` left unapplied is named under the layer that would have
    /// applied it. It folds into `HTTPRoute` at load, and `Layers::run` counts it
    /// there; reporting it under an `Ingress` layer would name a layer the apply
    /// never runs.
    #[test]
    fn an_unattempted_ingress_is_named_under_the_httproute_layer() {
        let doc: super::manifest::ManifestDoc = serde_yaml::from_str(
            "apiVersion: delonix.io/v1\nkind: Ingress\nmetadata: { name: shop }\nspec: {}\n",
        )
        .unwrap();
        let docs = vec![doc];
        let left = unattempted_of(&[k::HTTP_ROUTE], &docs);
        assert_eq!(
            left,
            vec![(k::HTTP_ROUTE.to_string(), vec!["shop".to_string()])],
            "{left:?}"
        );
        // And the apply never RUNS a layer named `Ingress` to report it under —
        // `layer_index` answers `Some` for it only because it folds the name to
        // `HTTPRoute` first. That is why the fold above is not decoration.
        let order = apply_order_for(&docs).expect("acyclic");
        assert!(!order.contains(&k::INGRESS), "{order:?}");
        assert!(order.contains(&k::HTTP_ROUTE), "{order:?}");
    }

    /// **Every Kind the facts table says the stack applies IS a layer.**
    ///
    /// The test that was missing, and whose absence let `kind: Pipeline` ship in
    /// a state where the engine reported applying it and applied nothing.
    /// `apply_order_for` derives the order from `LAYERS` alone, so a Kind with
    /// `in_stack: true` and no row there is never a step — and nothing says so:
    /// the «kinds not supported by the stack» warning is for `in_stack: false`,
    /// and `apply_layer`'s own arm sits there as dead code with a comment
    /// claiming «This match and LAYERS are the same list».
    ///
    /// Measured 2026-12-14 against the unmodified binary, before the row was
    /// added: `plan -f examples/pipeline/pipeline.yaml` promised
    /// `Summary: 2 to create`; `apply` of the same file printed zero bytes on
    /// both streams, exited 0, created no `<root>/pipelines/` directory, and
    /// stored a revision reading `{"ok": true, "summary": {"create": 2}}`.
    ///
    /// The assertion runs in BOTH directions on purpose. A layer whose facts row
    /// says `in_stack: false` is the same defect seen from the other side: the
    /// stack would apply a Kind that the table, `stack ls` and the
    /// `stack_group_absent_reason` all describe as outside the cycle.
    #[test]
    fn every_in_stack_kind_is_a_layer() {
        let declared: Vec<&str> = super::super::kinds::all()
            .filter(|f| f.in_stack)
            .map(|f| f.kind)
            .collect();
        let missing: Vec<&str> = declared
            .iter()
            .copied()
            .filter(|k| layer_index(k).is_none())
            .collect();
        assert!(
            missing.is_empty(),
            "these Kinds say `in_stack: true` and have no row in LAYERS, so \
             `apply` walks straight past them, prints nothing, exits 0 and stores \
             a revision saying it succeeded: {missing:?}"
        );

        let extra: Vec<&str> = LAYERS
            .iter()
            .map(|l| l.kind)
            .filter(|k| !declared.contains(k))
            .collect();
        assert!(
            extra.is_empty(),
            "these Kinds are LAYERS and their facts row says `in_stack: false`, \
             so the stack applies what the table calls outside its cycle: {extra:?}"
        );
    }

    /// **Parity on the published examples (ADR-0088 A4).** For every manifest in
    /// `examples/`, the order the reference graph derives is byte-for-byte the
    /// historical apply order. The FACTS/declaration order is the topological
    /// tie-break, and every reference an example expresses points DOWN that order,
    /// so the sort reproduces it — this is the proof, run on the real files and
    /// the real reference extraction, that deriving the order changed nothing.
    #[test]
    fn the_reference_graph_does_not_reorder_the_examples() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        // Depth-first over the tree, collecting *.yaml / *.yml.
        let mut stack = vec![root.clone()];
        let mut files = Vec::new();
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if matches!(
                    p.extension().and_then(|x| x.to_str()),
                    Some("yaml") | Some("yml")
                ) {
                    files.push(p);
                }
            }
        }
        assert!(
            files.len() >= 10,
            "expected the examples tree at {root:?} — found {} files",
            files.len()
        );
        let hist = historical_apply_order();
        let mut checked = 0;
        for f in &files {
            // The real `load` — a manifest an example cannot even load is not this
            // test's subject (another test owns that); skip it.
            let Ok(docs) = manifest::load(f) else {
                continue;
            };
            let order = apply_order_for(&docs)
                .unwrap_or_else(|cycle| panic!("{f:?}: unexpected reference cycle {cycle:?}"));
            assert_eq!(order, hist, "{f:?} derived a different apply order");
            checked += 1;
        }
        assert!(
            checked >= 5,
            "only {checked} examples loaded — the walk is wrong"
        );
    }

    /// The order derivation refuses a cyclic graph, naming the loop. Today no
    /// manifest can express one (every reference points down the Kind order, so
    /// the graph is acyclic by construction) — this exercises the guard ADR-0088
    /// A4 installs for when `dependsOn`/`outputRef` arrive, on the very sort the
    /// apply and the plan call.
    #[test]
    fn a_cycle_in_the_graph_is_refused_naming_the_path() {
        // A clean DAG sorts back into declaration order (index tie-break).
        assert_eq!(toposort(3, &[vec![], vec![0], vec![1]]), Ok(vec![0, 1, 2]));
        // 0 -> 1 -> 2 -> 0 (each needs the next): no order exists.
        let cyclic = vec![vec![2], vec![0], vec![1]];
        let err = toposort(3, &cyclic).expect_err("a cycle has no topological order");
        // The path names every node on the loop and ends where it began.
        assert_eq!(err.first(), err.last());
        let on_loop: std::collections::BTreeSet<usize> = err.iter().copied().collect();
        assert_eq!(on_loop, [0, 1, 2].into_iter().collect());
        // An acyclic manifest is accepted — the plan/apply gate stays silent.
        assert!(refuse_reference_cycle(&[]).is_ok());
    }

    /// A Kind a `destroy` can find owned is one it removes or one that leaves with its
    /// target. A policy was neither, and stopped the destroy halfway.
    #[test]
    fn a_policy_leaves_with_the_workload_it_governs() {
        assert!(super::goes_with_its_target(k::FIREWALL_POLICY));
        for kind in convergent()
            .into_iter()
            .filter(|c| crate::cmd::kinds::has_teardown(c))
        {
            assert!(!super::goes_with_its_target(kind), "{kind} has a teardown");
        }
    }

    /// Teardown must be the REVERSE of creation: pulling a network out from
    /// under the containers still attached to it, or a volume from under a
    /// container that mounts it, is how a destroy leaves a mess behind.
    ///
    /// The order is DERIVED from `cmd::kinds` rather than written down a second
    /// time, so the two cannot drift apart — this test is what fixes that
    /// property, not just the current ordering.
    #[test]
    fn removal_order_is_the_inverse_of_creation() {
        let mk = |kind: &str| super::reconcile::Change {
            kind: kind.to_string(),
            name: "x".into(),
            action: super::reconcile::Action::Delete,
            reason: None,
            cold_fields: vec![],
            reboot_fields: vec![],
            owner: None,
            conditions: vec![],
            diffs: vec![],
            changed: true,
            plan_digest: None,
        };
        // Deliberately fed in creation order, to prove the function reorders.
        let changes: Vec<_> = ["Network", "Volume", "Container", "Pod"]
            .iter()
            .map(|k| mk(k))
            .collect();
        let order: Vec<&str> = super::teardown_order(&changes)
            .iter()
            .map(|c| c.kind.as_str())
            .collect();
        assert_eq!(order, vec!["Pod", "Container", "Volume", "Network"]);

        // And it really is derived: every ordered kind keeps the relative
        // position `cmd::kinds` gives it, reversed.
        let idx = |k: &str| {
            crate::cmd::kinds::stack_kinds()
                .position(|x| x == k)
                .unwrap()
        };
        assert!(idx("Network") < idx("Volume"));
        assert!(idx("Volume") < idx("Container"));
        assert!(idx("Container") < idx("Pod"));
    }

    /// A `kind: Pod` is a reference target like any other workload.
    ///
    /// Before this, `Pod` was recommended and unusable at the same time: with
    /// `Container` on sunset, a manifest that followed the advice had EVERY
    /// reference to it — `Dependency`, `NetworkPolicy`, `HTTPRoute` — rejected
    /// with «not a declared or existing Container». Found by converting the
    /// published examples, not by reading the code.
    #[test]
    fn a_pod_is_a_reference_target_like_a_container() {
        let docs: Vec<super::manifest::ManifestDoc> = [
            "apiVersion: compute.delonix.io/v1alpha1\nkind: Pod\nmetadata: { name: db }\nspec: { containers: [{ name: db, image: alpine }] }\n",
            "apiVersion: networking.delonix.io/v1alpha1\nkind: Dependency\nmetadata: { name: d }\nspec: { from: db, to: db }\n",
        ]
        .iter()
        .map(|y| serde_yaml::from_str(y).unwrap())
        .collect();
        let issues = super::validate_graph_with(&docs, &[], &[], &[], &[]);
        assert!(issues.is_empty(), "{issues:?}");
    }

    /// **Silent loss on a security surface.** `apply_fw_doc` REPLACES the rules
    /// of a direction, so two policies for the same target+direction make the
    /// second erase the first's rules — and both reported success. Measured:
    /// `stack validate` said "OK, all references resolved" for exactly that
    /// manifest.
    ///
    /// Refused and not merged, unlike `kind: Dependency`: a Dependency declares
    /// ONE peer's access and several add up; a FirewallPolicy declares the WHOLE
    /// desired state of a direction, `defaultPolicy` included, so two are two
    /// answers to the same question.
    #[test]
    fn two_policies_for_the_same_target_and_direction_are_refused() {
        let mk = |name: &str, dir: &str| -> super::manifest::ManifestDoc {
            serde_yaml::from_str(&format!(
                "apiVersion: delonix.io/v1\nkind: NetworkPolicy\nmetadata: {{ name: {name} }}\nspec: {{ direction: {dir}, target: db }}\n"
            ))
            .unwrap()
        };
        let two = vec![mk("a", "ingress"), mk("b", "ingress")];
        let issues = super::validate_graph_with(&two, &[], &[], &["db".into()], &[]);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].contains("ingress") && issues[0].contains("db"),
            "{issues:?}"
        );

        // One per DIRECTION does not collide — they are desired states of
        // different things, and that is how a complete policy is written.
        let per_direction = vec![mk("a", "ingress"), mk("b", "egress")];
        assert!(
            super::validate_graph_with(&per_direction, &[], &[], &["db".into()], &[]).is_empty()
        );
    }

    /// Every convergent Kind in the table — the source that `converge_and_stamp`
    /// and `actual_of` also consult.
    fn convergent() -> Vec<&'static str> {
        crate::cmd::kinds::all()
            .filter(|f| f.converges)
            .map(|f| f.kind)
            .collect()
    }

    /// **Three lists that must agree, and that drifted.** The `converges` column
    /// decides THREE things — whether `actual_of` probes presence instead of
    /// using the adapter, whether `converge_and_stamp` applies an Update, and
    /// whether it stamps ownership — while the `match` arms in `desired_of` and
    /// the `--fields` table are still written separately.
    ///
    /// It actually happened, back when this was a constant off to the side: `Vm`,
    /// `FirewallPolicy` and `ShareVolume` gained an adapter and were left out, so
    /// `converge_and_stamp` SKIPPED them. The symptom hid because each Kind's
    /// `apply` still runs on the old chain and is idempotent — they converged by
    /// the wrong path, and the observed result looked right.
    ///
    /// The single table closes the divergence between the three CONSUMERS; this
    /// test is still needed because `--fields` and `desired_of` are not derived
    /// from it.
    #[test]
    fn the_three_lists_of_convergent_kinds_agree() {
        // Everything the table declares must have a row in `--fields`...
        let with_fields: Vec<&str> = compared_fields_table()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        for k in convergent() {
            assert!(
                with_fields.contains(&k),
                "{k} converges but `--fields` does not say which fields it compares"
            );
        }
        // ...and the inverse: nothing in `--fields` may be outside it, otherwise
        // the table promises a comparison the apply never makes.
        for k in with_fields {
            assert!(
                crate::cmd::kinds::converges(k),
                "`--fields` lists {k} but converge_and_stamp skips it"
            );
        }
        // And a convergent Kind can never have a non-convergence excuse.
        for k in convergent() {
            assert_eq!(
                super::not_converged_reason(k),
                super::NOT_CONVERGED_GENERIC,
                "{k} converges and yet has a reason not to converge"
            );
        }
    }

    /// The Kinds in the stack cycle with no observable presence — `presence`
    /// returns `-` for them, and that is the marker `wait` has to read as ready.
    ///
    /// Comes from the `presence` column of `cmd::kinds` and no longer from a list
    /// written here: it was the sixth parallel list, and the least visible one.
    ///
    /// **`NetworkRoute` is not among them**, and the reason is the change that
    /// brought it into the convergent set: it gained its own record
    /// (`infra::RouteDef`), so it gained a genuinely observable presence —
    /// `yes`/`no`, with the live state alongside. Classifying it as declarative
    /// would make `wait` call a route that does not exist yet ready.
    fn declarative() -> Vec<&'static str> {
        crate::cmd::kinds::all()
            .filter(|f| f.in_stack && f.presence == crate::cmd::kinds::Presence::Declarative)
            .map(|f| f.kind)
            .collect()
    }

    /// **A `-` presence marker is not "absent".** `wait` decided readiness with
    /// `present == "yes"`, and declarative Kinds NEVER say `"yes"` — any manifest
    /// with one of them exhausted the whole `--timeout` and exited with an error
    /// about a stack that was entirely running.
    ///
    /// `"?"` stays pending on purpose: it is also what a store error returns, and
    /// calling an unknown "ready" is the same defect in reverse.
    #[test]
    fn a_declarative_kind_does_not_stay_pending_forever() {
        assert_eq!(
            declarative().len(),
            4,
            "the list changed — double-check `presence`"
        );
        for k in declarative() {
            assert!(
                !super::is_pending("-", k, "declarative"),
                "{k} is declarative and would stay pending forever"
            );
        }
        // Absent stays pending — that is what `wait` exists to wait for.
        assert!(super::is_pending("no", "Container", "-"));
        assert!(super::is_pending("no", "VirtualMachine", "-"));
        // Present is judged by state, as before.
        assert!(!super::is_pending("yes", "Container", "Running"));
        assert!(super::is_pending("yes", "Container", "Exited"));
        assert!(super::is_pending("yes", "Container", "unhealthy"));
        assert!(!super::is_pending("yes", "Volume", "-"));
        // Unknown (unreadable store) is NOT ready.
        assert!(super::is_pending(
            "?",
            "Volume",
            "permission denied: /var/lib/delonix/volumes"
        ));
    }

    /// ADR-0088 A2: `Ready` is the uniform condition `wait` blocks on, and it is
    /// the exact INVERSE of the internal `is_pending` — the proof that adding it
    /// did not change what `wait` does. Covers the four presence markers and the
    /// Kinds with and without a runtime status.
    /// The rolling instances group by the Pod they belong to, in the
    /// lowering's order, with that Pod's batch; a Pod that is not rolling
    /// stays out even when its sibling instances roll.
    #[test]
    fn rolling_instances_group_by_their_pod_in_order() {
        let docs = super::manifest::load_str(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: web }\n\
             spec: { replicas: 3, strategy: { rollingUpdate: { maxUnavailable: 2 } }, containers: [{ name: w, image: nginx }] }\n\
             ---\napiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: db }\n\
             spec: { replicas: 2, containers: [{ name: d, image: postgres }] }\n",
            "t",
        )
        .unwrap();
        let rolling: Vec<String> = ["db-1", "web-2", "web-0", "db-0"]
            .map(String::from)
            .to_vec();
        let groups = super::rollout_groups(&docs, &rolling);
        assert_eq!(
            groups,
            vec![
                (
                    "web".to_string(),
                    2,
                    vec!["web-0".to_string(), "web-2".to_string()]
                ),
                (
                    "db".to_string(),
                    1,
                    vec!["db-0".to_string(), "db-1".to_string()]
                ),
            ]
        );
    }

    #[test]
    fn ready_is_the_uniform_inverse_of_pending() {
        assert!(super::is_ready("-", "HTTPRoute", "-")); // declarative: ready
        assert!(!super::is_ready("no", "Container", "absent")); // absent
        assert!(!super::is_ready("?", "Volume", "?")); // unreadable store
        assert!(super::is_ready("yes", "Container", "Running"));
        // What `presence` actually reports for a Pod and a health-checked
        // Container, judged by the same predicate `stack wait` uses.
        assert!(super::is_ready(
            "yes",
            "Pod",
            &super::pod_status_of(&["running".into(), "running".into()])
        ));
        assert!(!super::is_ready(
            "yes",
            "Pod",
            &super::pod_status_of(&["running".into(), "stopped".into()])
        ));
        assert!(!super::is_ready(
            "yes",
            "Pod",
            &super::pod_status_of(&["running".into(), "starting".into()])
        ));
        assert!(!super::is_ready("yes", "Container", "starting"));
        assert!(super::is_ready("yes", "VirtualMachine", "running"));
        assert!(super::is_ready("yes", "Volume", "anything")); // store-only: ready by existing
        for p in ["yes", "no", "-", "?"] {
            for kind in ["Container", "VirtualMachine", "Volume", "HTTPRoute"] {
                for st in ["Running", "starting", "healthy", "-", "absent", "?"] {
                    assert_eq!(
                        super::is_ready(p, kind, st),
                        !super::is_pending(p, kind, st),
                        "{p}/{kind}/{st}"
                    );
                }
            }
        }
    }

    /// A running container with a monitored check reports the check: `wait`
    /// holds until it passes, and an unhealthy one is not ready. Without a
    /// check, or with `--no-healthcheck`, it is the run state as before.
    #[test]
    fn a_health_checked_container_is_ready_only_when_healthy() {
        use delonix_compute::{Health, HealthState};
        let mut c = delonix_compute::Container::new(
            "id1".into(),
            "web".into(),
            "nginx".into(),
            vec!["nginx".into()],
            "64M".into(),
        );
        c.status = delonix_model::records::Status::Running;
        assert_eq!(super::reported_status(&c), "running");
        c.health = Some(
            serde_json::from_value(serde_json::json!({
                "interval_secs": 5, "timeout_secs": 2, "retries": 3, "start_period_secs": 0
            }))
            .unwrap(),
        );
        assert_eq!(super::reported_status(&c), "starting");
        assert!(!super::is_ready(
            "yes",
            "Container",
            &super::reported_status(&c)
        ));
        for (h, ready) in [
            (Health::Starting, false),
            (Health::Healthy, true),
            (Health::Unhealthy, false),
        ] {
            c.health_state = Some(HealthState {
                health: h,
                failing_streak: 0,
                last_exit: 0,
                checked_unix: 0,
            });
            assert_eq!(
                super::is_ready("yes", "Container", &super::reported_status(&c)),
                ready,
                "{h}"
            );
        }
        c.no_healthcheck = true;
        assert_eq!(super::reported_status(&c), "running");
    }

    /// ADR-0088 A5: `stack apply --plan <file>` reads the `planDigest` of each
    /// change from a saved `stack plan -o json`, feeding them to the SAME stale
    /// gate `--plan-digest` uses. A file that is not a plan array is a clear
    /// error; a plan with no digests gates nothing (like no `--plan-digest`).
    #[test]
    fn plan_file_digests_are_read_for_the_stale_gate() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("plan.json");
        std::fs::write(
            &good,
            r#"[{"kind":"NetworkGateway","name":"gw","action":"update","planDigest":"abc123"},
                {"kind":"Container","name":"web","action":"create"}]"#,
        )
        .unwrap();
        assert_eq!(
            super::digests_from_plan_file(&good).unwrap(),
            vec!["abc123".to_string()],
            "only the changes that carry a planDigest are read"
        );

        // A plan with nothing to gate (no digests) is an empty list, not an error.
        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, "[]").unwrap();
        assert!(super::digests_from_plan_file(&empty).unwrap().is_empty());

        // A file that is not a plan array is refused, not read as "gate nothing".
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "not a plan").unwrap();
        assert!(super::digests_from_plan_file(&bad).is_err());
    }

    /// A Kind that `apply` applies must have an arm in `presence()`, otherwise it
    /// falls into `_ => ("?", "unsupported kind")` — which `ls`/`describe` print
    /// and `wait` counts as pending forever. It happened with `NetworkRoute`,
    /// which is in the stack cycle and is applied as soon as it exists.
    ///
    /// No I/O: `util::state_root()` only builds a `PathBuf` and these arms never
    /// open any store.
    #[test]
    fn every_declarative_kind_has_an_arm_in_presence() {
        let d = docs("apiVersion: delonix.io/v1\nkind: Network\nmetadata:\n  name: n1\nspec: {}\n");
        let doc = &d[0];
        for k in declarative() {
            assert!(
                crate::cmd::kinds::in_stack(k),
                "{k} left the stack cycle — this test no longer says what it promises"
            );
            let (present, status) = super::presence(k, doc, &[]);
            assert_eq!(present, "-", "{k}: presence returned {present}/{status}");
        }
    }

    /// The inverse of the assertion above, and the piece that was missing — this
    /// is where `kind: NetworkRoute` slipped in.
    ///
    /// It was added to the stack cycle, to `apply` and to `validate_graph`, ended
    /// up NOT converging, and **nothing failed**: the generic reason covered it.
    /// The result is the worst of both worlds — the plan prints it with `!` and a
    /// phrase that reads like "nobody got there", when what was actually happening
    /// was that an EXCEPTION to network isolation could not be closed by the
    /// manifest that opened it.
    ///
    /// Either the Kind converges, or the concrete obstacle is written down. There
    /// is no third option, and that is what this test now demands.
    #[test]
    fn every_non_convergent_kind_has_a_specific_reason() {
        for k in crate::cmd::kinds::stack_kinds().filter(|k| !crate::cmd::kinds::converges(k)) {
            assert_ne!(
                super::not_converged_reason(k),
                super::NOT_CONVERGED_GENERIC,
                "{k} does not converge and carries the generic reason — \
                 \"does not converge in this version\" reads like \"nobody got there\". \
                 Either the Kind converges, or the concrete obstacle is written in \
                 `not_converged_reason`."
            );
        }
    }

    /// A Kind that converges must be able to be TORN DOWN, or say why not.
    ///
    /// The half-hole sibling of the previous one: a convergent, ownable Kind
    /// enters the plan, `--prune` promises to remove it, and `destroy_one` falls
    /// into the generic arm with "not implemented" **halfway through a destroy** —
    /// after already removing the earlier resources in teardown order. A destroy
    /// that fails halfway is worse than one that refuses up front.
    #[test]
    fn every_convergent_kind_has_teardown_or_reason() {
        for k in convergent() {
            let removable = crate::cmd::kinds::has_teardown(k);
            let has_reason = super::no_teardown_reason(k).is_some();
            assert!(
                removable || has_reason,
                "{k} converges but `destroy_one` neither removes it nor says why — \
                 a `--prune` promises it and the destroy refuses it halfway"
            );
            assert!(
                !(removable && has_reason),
                "{k} has teardown AND a reason for having none — \
                 the two cannot both be true"
            );
        }
        // And the inverse: nothing is removed that does not converge, otherwise
        // teardown crosses a Kind the plan never named.
        for k in crate::cmd::kinds::all()
            .filter(|f| f.teardown)
            .map(|f| f.kind)
        {
            assert!(
                crate::cmd::kinds::converges(k),
                "teardown removes {k}, which does not converge"
            );
        }
    }
}
