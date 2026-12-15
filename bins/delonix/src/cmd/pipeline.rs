//! `kind: Pipeline` — ADR-0137. **F1** is the Kind (this module): the facts
//! row, the record, the validation and the generic verbs. **F2** is the
//! executor, `delonix pipeline run`, in [`super::pipeline_run`]. Applying a
//! Pipeline still runs nothing: a run happens when it is asked for, and the
//! timer that asks on a schedule is F3.
//!
//! `delonix get pipelines`, `describe pipeline <name>` and `delete pipeline
//! <name>` route into the helpers at the bottom of this module. `pipeline run`
//! is the one imperative leaf so far; `status`, `suspend`, `resume` and `import`
//! arrive with the phases that give them something to do.
//!
//! What F1 *does* carry is the validation, because that is where the ADR's
//! decisions become code that refuses:
//!
//! - **D1** — a document with no `propose` is refused. A Pipeline never applies,
//!   so one with nothing to propose to has nothing it could do, and saying so at
//!   apply time is better than a run that discovers it later.
//! - **D5** — a step may name `secretFiles`; a `secretEnv` is refused BY NAME
//!   rather than dropped, the house pattern `kind: Config` set for
//!   `valueFrom.configMapKeyRef`.
//! - **D8** — in `mode: attached` a step image must be a digest. A tag is
//!   tolerated in `native`.
//! - **D11** — `source.ref` is one ref, never a pattern.
//!
//! plus the graph itself: duplicate step names, a `needs` that names nothing,
//! and a cycle. A pipeline whose graph cannot run should never reach a record.

use super::kinds as k;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use delonix_model::{Error, Result};
use delonix_node::now_unix;
use delonix_state::{PipelineRecord, PipelineStore};
use serde::Deserialize;

use super::manifest::{self, ManifestDoc};
use super::output;
use super::util::state_root;

/// Which half of ADR-0137 this Pipeline is.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    /// Hosted on GitHub or GitLab: the forge keeps the pull request and the
    /// merge button, the node polls the ref and executes.
    Attached,
    /// A local project, or a site with no egress: the engine is the whole CI.
    Native,
}

/// `spec` of `kind: Pipeline`.
///
/// `source` is **the GitOpsSource block itself** (`super::gitops::SourceSpec`),
/// not a copy of it: the ADR's claim is that a Pipeline borrows that shape, and
/// a second struct with the same field names would be a second thing to keep in
/// agreement — the defect `domain/kinds.rs` exists to have removed.
// F2 reads `workspace`, `safety` and `retention`; `forge` is read by F6 and
// `observe` by F5, so the struct keeps a `dead_code` allow until the last of
// them is consumed.
#[allow(dead_code)]
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct PipelineSpec {
    pub(crate) mode: Mode,
    pub(crate) source: super::gitops::SourceSpec,
    /// Only meaningful in `mode: attached`, and gated on the egress spike of the
    /// ADR's objection 4 — F1 stores it and nothing reads it yet.
    #[serde(default)]
    pub(crate) forge: Option<ForgeSpec>,
    #[serde(default)]
    pub(crate) workspace: Option<WorkspaceSpec>,
    pub(crate) steps: Vec<StepSpec>,
    /// D1: required. A Pipeline never applies, so it must say what it proposes to.
    pub(crate) propose: ProposeSpec,
    #[serde(default)]
    pub(crate) observe: Option<ObserveSpec>,
    #[serde(default)]
    pub(crate) safety: Option<SafetySpec>,
    #[serde(default)]
    pub(crate) retention: Option<RetentionSpec>,
}

// F1 PARSES and STORES this block and does not consume it: F6 reads it, and F6 is gated on the egress spike of objection 4
// The `dead_code` allow is scoped to the struct for that reason, and the phase
// that reads it is the phase that removes the allow.
#[allow(dead_code)]
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct ForgeSpec {
    /// `github` or `gitlab`.
    pub(crate) kind: String,
    /// A `kind: Secret` holding a token whose only scope writes status.
    #[serde(rename = "statusRef")]
    pub(crate) status_ref: String,
    #[serde(default, rename = "checkName")]
    pub(crate) check_name: Option<String>,
    #[serde(default, rename = "reportSteps")]
    pub(crate) report_steps: bool,
}

#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct WorkspaceSpec {
    /// The ceiling on the run's ephemeral workspace (`8Gi`), which is removed
    /// when the run ends. A step that leaves it larger fails the run.
    pub(crate) size: String,
}

/// `deny_unknown_fields` on purpose: the richer step types of the ADR —
/// `scan`, `admit`, `publish`, `release` and `uses` — arrive with F4 and F7, and
/// an F1 binary that silently ignored one would run a pipeline whose author
/// believed it was scanning. Refused by name, like everything else here.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepSpec {
    pub(crate) name: String,
    /// The image the step runs. D8: a digest in `attached`, a tag tolerated in
    /// `native`.
    #[serde(default)]
    pub(crate) image: Option<String>,
    #[serde(default)]
    pub(crate) run: Option<String>,
    #[serde(default)]
    pub(crate) needs: Vec<String>,
    /// D5: secrets arrive as FILES under `/run/secrets`, by the `secretFiles`
    /// the `kind: Job` this step lowers to (D2) already understands.
    #[serde(default, rename = "secretFiles")]
    pub(crate) secret_files: Vec<String>,
    /// D5: present only to be REFUSED by name. A secret in an environment
    /// variable leaks into logs, into `ps` and into every child process, so the
    /// request is named rather than quietly ignored.
    ///
    /// `schemars(skip)`: the field is accepted by the PARSER so the refusal can
    /// name it, and kept OUT of the published schema on purpose — a schema that
    /// advertised `secretEnv` would suggest it works. A client validating
    /// against the schema gets «additional property not allowed», the engine
    /// gets the named refusal, and neither reads as «accepted».
    #[serde(default, rename = "secretEnv")]
    #[schemars(skip)]
    pub(crate) secret_env: Option<serde_yaml::Value>,
    #[serde(default)]
    pub(crate) cache: Vec<String>,
}

#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct ProposeSpec {
    /// The `GitOpsSource` that applies what this pipeline produces.
    pub(crate) to: String,
    /// D4: `release` by default, `commit` by explicit opt-in.
    #[serde(default = "propose_as_release")]
    pub(crate) r#as: String,
}

fn propose_as_release() -> String {
    "release".into()
}

// F1 PARSES and STORES this block and does not consume it: F5 reads it — the single end-to-end state
// The `dead_code` allow is scoped to the struct for that reason, and the phase
// that reads it is the phase that removes the allow.
#[allow(dead_code)]
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct ObserveSpec {
    #[serde(rename = "gitopsSource")]
    pub(crate) gitops_source: String,
    #[serde(default = "observe_until_plan_empty")]
    pub(crate) until: String,
    #[serde(default)]
    pub(crate) timeout: Option<String>,
}

fn observe_until_plan_empty() -> String {
    "plan-empty".into()
}

/// The same shape as a `GitOpsSource`'s `safety`, and deliberately NOT a
/// `#[serde(flatten)]` of it: the two diverge at `timeout` and
/// `maxConcurrentRuns`, and a flatten would leave a reader unable to tell which
/// Kind owns which field.
// F2 reads `timeout` (the run's deadline). `allow`, `prune`, `maximumDeletes`
// and `protectedResources` bound what a PROPOSAL may cause, which is F4/F5;
// `maxConcurrentRuns` is a ceiling F2 always meets by running one at a time.
#[allow(dead_code)]
#[derive(Debug, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct SafetySpec {
    #[serde(default)]
    pub(crate) allow: Vec<String>,
    #[serde(default)]
    pub(crate) prune: bool,
    #[serde(default, rename = "maximumDeletes")]
    pub(crate) maximum_deletes: Option<u32>,
    #[serde(default, rename = "protectedResources")]
    pub(crate) protected_resources: Vec<String>,
    #[serde(default)]
    pub(crate) timeout: Option<String>,
    #[serde(default, rename = "maxConcurrentRuns")]
    pub(crate) max_concurrent_runs: Option<u32>,
}

#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct RetentionSpec {
    /// D7: a COUNT of runs, never a number of days — a count is bounded on disk
    /// and a duration is not.
    pub(crate) runs: u32,
}

/// `delonix pipeline` — the imperative side of `kind: Pipeline` (ADR-0137).
#[derive(clap::Subcommand)]
pub enum PipelineCmd {
    /// Run a pipeline now: check its source out, run its steps in `needs` order, record the run.
    ///
    /// Each step runs as a `kind: Job` named `<pipeline>-<run>-<step>` on an
    /// ephemeral workspace mounted at /workspace; a step whose image, command,
    /// secret names and incoming workspace are unchanged is answered from the
    /// cache. The run is recorded under <root>/pipelines/<ns>.<name>/runs/ with
    /// its log, secret values redacted. Nothing is applied (ADR-0137 D1).
    Run {
        /// The pipeline's name.
        name: String,
        /// The pipeline's namespace.
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
    },
}

/// Dispatches `delonix pipeline <action>`.
pub fn run(action: PipelineCmd) -> Result<()> {
    match action {
        PipelineCmd::Run { name, namespace } => super::pipeline_run::run(&namespace, &name),
    }
}

/// Names accepted in the `kind: Pipeline` `spec`, for the unknown-field warning.
pub(crate) const PIPELINE_SPEC_FIELDS: &[&str] = &[
    "mode",
    "source",
    "forge",
    "workspace",
    "steps",
    "propose",
    "observe",
    "safety",
    "retention",
];

/// Everything F1 refuses, in one pass, so that a document that cannot run never
/// reaches a record. Each refusal names the decision it comes from.
pub(crate) fn validate(name: &str, spec: &PipelineSpec) -> Result<()> {
    let invalid = |msg: String| -> Error { Error::Invalid(msg) };

    // D11 — one ref, never a pattern.
    // The field is `git_ref` and the YAML key is `ref`: `SourceSpec` renames it,
    // because `ref` is a Rust keyword.
    if spec.source.git_ref.contains('*') {
        return Err(invalid(super::po::tf(
            "Pipeline '{name}': source.ref is one ref, not a pattern — a ref pattern arrives with per-PR environments (ADR-0137 D11)",
            &[("name", name)],
        )));
    }

    // `forge` belongs to `attached` alone.
    if spec.forge.is_some() && spec.mode == Mode::Native {
        return Err(invalid(super::po::tf(
            "Pipeline '{name}': forge is for mode: attached — a native pipeline writes status nowhere",
            &[("name", name)],
        )));
    }

    if spec.steps.is_empty() {
        return Err(invalid(super::po::tf(
            "Pipeline '{name}': no steps",
            &[("name", name)],
        )));
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for s in &spec.steps {
        if !seen.insert(s.name.as_str()) {
            return Err(invalid(super::po::tf(
                "Pipeline '{name}': two steps named '{step}'",
                &[("name", name), ("step", &s.name)],
            )));
        }

        // D5 — a secret in a variable is refused by name, not dropped.
        if s.secret_env.is_some() {
            return Err(invalid(super::po::tf(
                "Pipeline '{name}', step '{step}': secretEnv is refused — a secret reaches a step as a file under /run/secrets, named in secretFiles (ADR-0137 D5)",
                &[("name", name), ("step", &s.name)],
            )));
        }

        // D8 — a digest in attached, a tag tolerated in native.
        if let Some(image) = &s.image {
            if spec.mode == Mode::Attached && !image.contains("@sha256:") {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': mode: attached requires an image digest, '{image}' is a tag (ADR-0137 D8)",
                    &[("name", name), ("step", &s.name), ("image", image)],
                )));
            }
        }
    }

    // A `needs` that names nothing is a graph that cannot be ordered.
    for s in &spec.steps {
        for n in &s.needs {
            if !seen.contains(n.as_str()) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': needs '{missing}', which is not a step of this pipeline",
                    &[("name", name), ("step", &s.name), ("missing", n)],
                )));
            }
            if n == &s.name {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': needs itself",
                    &[("name", name), ("step", &s.name)],
                )));
            }
        }
    }

    if let Some(cycle) = first_cycle(&spec.steps) {
        return Err(invalid(super::po::tf(
            "Pipeline '{name}': the steps form a cycle: {cycle}",
            &[("name", name), ("cycle", &cycle)],
        )));
    }

    Ok(())
}

/// The first cycle in the `needs` graph, as `a → b → a`, or `None`.
///
/// A plain iterative Kahn peel rather than a recursive walk: the message has to
/// NAME the members, and a stack overflow on a hand-written manifest would be a
/// worse failure than the cycle it is reporting.
fn first_cycle(steps: &[StepSpec]) -> Option<String> {
    let mut pending: BTreeMap<&str, BTreeSet<&str>> = steps
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                s.needs.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    loop {
        let ready: Vec<&str> = pending
            .iter()
            .filter(|(_, needs)| needs.is_empty())
            .map(|(n, _)| *n)
            .collect();
        if ready.is_empty() {
            break;
        }
        for r in ready {
            pending.remove(r);
            for needs in pending.values_mut() {
                needs.remove(r);
            }
        }
    }
    (!pending.is_empty()).then(|| {
        pending
            .keys()
            .copied()
            .collect::<Vec<_>>()
            .join(" \u{2192} ")
    })
}

/// Applies the `kind: Pipeline` documents (called by `stack apply`). F1 writes
/// the record and nothing else: no timer is installed and no step runs.
pub fn apply(docs: &[ManifestDoc], _base: &Path) -> Result<()> {
    let store = PipelineStore::open(state_root())?;
    for doc in manifest::of_kind(docs, k::PIPELINE) {
        let name = &doc.metadata.name;
        let namespace = doc
            .metadata
            .namespace
            .clone()
            .unwrap_or_else(|| "default".into());
        let spec: PipelineSpec = manifest::spec_of(doc)?;
        validate(name, &spec)?;

        let previous = store.load(&namespace, name).ok();
        store.save(&PipelineRecord {
            namespace: namespace.clone(),
            name: name.clone(),
            // `ManifestDoc.spec` is a public `serde_yaml::Value`: the record keeps
            // the document as it was read, so F2 reads the steps from the same
            // bytes F1 validated rather than from a second parse.
            spec: serde_json::to_value(&doc.spec)?,
            steps: spec.steps.iter().map(|s| s.name.clone()).collect(),
            mode: format!("{:?}", spec.mode).to_lowercase(),
            propose_to: spec.propose.to.clone(),
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            updated_unix: now_unix(),
        })?;

        let scoped = manifest::scoped_plan_name(&namespace, name);
        let steps = spec.steps.len();
        println!(
            "{}",
            match previous {
                None => super::po::tf(
                    "pipeline/{name}: created, {steps} steps — applying runs nothing, `delonix pipeline run` does",
                    &[("name", &scoped), ("steps", &steps.to_string())],
                ),
                Some(_) => super::po::tf(
                    "pipeline/{name}: updated, {steps} steps",
                    &[("name", &scoped), ("steps", &steps.to_string())],
                ),
            }
        );
    }
    Ok(())
}

/// The fields `stack plan` compares: the mode, where it proposes, and the step
/// graph. Not the whole spec — a change to `interval` re-arms a timer that F3
/// has not built yet, and a field nothing honours must not read as converged.
pub(crate) const RECONCILED_PIPELINE_FIELDS: &[&str] = &["mode", "proposeTo", "steps"];

pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: PipelineSpec = manifest::spec_of(doc)?;
    validate(&doc.metadata.name, &spec)?;
    Ok(super::reconcile::Desired {
        kind: k::PIPELINE.into(),
        name: manifest::plan_name(doc),
        fields: fields_of(
            &format!("{:?}", spec.mode).to_lowercase(),
            &spec.propose.to,
            &spec
                .steps
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>(),
        ),
        converges: true,
        ownable: true,
    })
}

pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    let Some(store) = PipelineStore::open_existing(state_root())? else {
        return Ok(Vec::new());
    };
    Ok(store
        .list()
        .into_iter()
        .map(|rec| super::reconcile::Actual {
            kind: k::PIPELINE.into(),
            name: manifest::scoped_plan_name(&rec.namespace, &rec.name),
            fields: fields_of(&rec.mode, &rec.propose_to, &rec.steps),
            owner: rec.labels.get(super::reconcile::STACK_LABEL).cloned(),
            last_applied: rec
                .annotations
                .get(super::reconcile::LAST_APPLIED)
                .and_then(|raw| super::reconcile::decode_last_applied(raw)),
            protect: rec.labels.contains_key(super::reconcile::PROTECT),
        })
        .collect())
}

fn fields_of(mode: &str, propose_to: &str, steps: &[String]) -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    f.insert("mode".into(), mode.to_string());
    f.insert("proposeTo".into(), propose_to.to_string());
    f.insert("steps".into(), steps.join(","));
    f
}

/// The dry-run view: the spec as it was read, with the defaults D4 and the
/// `observe` block fill in made visible.
pub(crate) fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: PipelineSpec = manifest::spec_of(doc)?;
    // The filled spec has to RE-PARSE as the same spec: `--dry-run` claims to
    // describe what will be applied, so a hand-built summary (step NAMES in
    // place of the steps, invented `proposeTo`/`proposeAs` keys) would describe
    // something the parser then refuses. Serializing the parsed struct is what
    // `kind: GitOpsSource` does, and it keeps the two directions in agreement
    // by construction.
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

/// The namespaces pipelines live in — for completion.
pub(crate) fn namespaces(root: &std::path::Path) -> Vec<String> {
    match PipelineStore::open_existing(root.to_path_buf()) {
        Ok(Some(store)) => store.list().into_iter().map(|r| r.namespace).collect(),
        _ => Vec::new(),
    }
}

// ---- generic-verb surface (get/describe/delete route here) ----

#[derive(serde::Serialize)]
struct PipelineLsRow {
    namespace: String,
    name: String,
    mode: String,
    steps: usize,
    propose_to: String,
    updated_unix: u64,
}

/// `delonix get pipelines`. In F1 the STEPS column is the whole truth there is
/// to tell: no run has ever happened, so there is no state column to print, and
/// printing an empty one would read as "idle" rather than "not built yet".
pub fn cmd_ls(output: output::OutputFormat) -> Result<()> {
    let output = super::config::resolve_output(&state_root(), output);
    let pipelines = match PipelineStore::open_existing(state_root())? {
        Some(store) => store.list(),
        None => Vec::new(),
    };
    if output == output::OutputFormat::Json {
        let rows: Vec<PipelineLsRow> = pipelines
            .into_iter()
            .map(|p| PipelineLsRow {
                namespace: p.namespace,
                name: p.name,
                mode: p.mode,
                steps: p.steps.len(),
                propose_to: p.propose_to,
                updated_unix: p.updated_unix,
            })
            .collect();
        return output::print_json(&rows);
    }
    let mut t = output::Table::new(&["NAMESPACE", "NAME", "MODE", "STEPS", "PROPOSES TO", "AGE"])
        .right_align(3);
    for p in pipelines {
        t.row(vec![
            p.namespace,
            p.name,
            p.mode,
            p.steps.len().to_string(),
            p.propose_to,
            output::fmt_age(p.updated_unix),
        ]);
    }
    t.print();
    Ok(())
}

/// `delonix describe pipeline <name>` — the step graph in apply order, which is
/// the one thing a reader of an F1 pipeline wants and cannot get from the YAML
/// without doing the topological sort by hand.
pub fn cmd_describe(names: &[String]) -> Result<()> {
    let store = PipelineStore::open_existing(state_root())?
        .ok_or_else(|| Error::NotFound("pipeline".into()))?;
    for raw in names {
        let (namespace, name) = split_scoped(raw);
        let p = store.load(&namespace, &name).map_err(Error::from)?;
        println!("Name:        {}", p.name);
        println!("Namespace:   {}", p.namespace);
        println!("Mode:        {}", p.mode);
        println!("Proposes to: {}", p.propose_to);
        println!("Steps:       {}", p.steps.join(" \u{2192} "));
        match super::pipeline_run::last_run(&p.namespace, &p.name) {
            None => println!("Last run:    never — `delonix pipeline run` starts one"),
            Some(r) => {
                let hits = r
                    .steps
                    .iter()
                    .filter(|s| s.cache == super::pipeline_run::CacheUse::Hit)
                    .count();
                println!(
                    "Last run:    {} {} of {} ({} of {} step(s) from the cache)",
                    r.run_id,
                    r.result,
                    &r.commit[..r.commit.len().min(12)],
                    hits,
                    r.steps.len()
                );
            }
        }
    }
    Ok(())
}

/// `delonix delete pipeline <name>`.
pub fn cmd_rm(names: &[String]) -> Result<()> {
    let store = PipelineStore::open(state_root())?;
    for raw in names {
        let (namespace, name) = split_scoped(raw);
        store.remove(&namespace, &name).map_err(Error::from)?;
        println!(
            "{}",
            super::po::tf(
                "pipeline '{name}' removed",
                &[("name", &manifest::scoped_plan_name(&namespace, &name))]
            )
        );
    }
    Ok(())
}

/// `<namespace>/<name>` or a bare `<name>` in `default`. The slash and not a dot,
/// because a dot is legal inside a name and would make the split ambiguous.
fn split_scoped(raw: &str) -> (String, String) {
    match raw.split_once('/') {
        Some((ns, n)) => (ns.to_string(), n.to_string()),
        None => ("default".to_string(), raw.to_string()),
    }
}

/// Stamps stack ownership on the record (`delonix.io/stack`), so a `destroy` or
/// an `apply --prune` of that stack removes this pipeline.
///
/// Without it, `stamp_all` fell through to its catch-all `_ => Ok(())` and the
/// record carried no owner: `plan` then answered «exists and belongs to no stack
/// — will be taken over» on every single re-apply of the manifest that created
/// it, and no `destroy` ever reached it.
pub(crate) fn stamp(
    plan: &str,
    stack: &str,
    fields: &BTreeMap<String, String>,
    protected: bool,
) -> Result<()> {
    let store = PipelineStore::open(state_root())?;
    let (namespace, name) = manifest::split_plan_name(plan);
    let mut rec = store.load(namespace, name).map_err(Error::from)?;
    rec.labels
        .insert(super::reconcile::STACK_LABEL.to_string(), stack.to_string());
    if protected {
        rec.labels
            .insert(super::reconcile::PROTECT.to_string(), "true".to_string());
    }
    rec.labels.insert(
        super::reconcile::MANAGED_BY.to_string(),
        "delonix".to_string(),
    );
    super::reconcile::stamp_annotations(&mut rec.annotations, fields, k::PIPELINE);
    store.save(&rec).map_err(Error::from)
}

/// Removes the record for a `--prune`, a `destroy` or a `Replace`.
///
/// ADR-0137 D7: what this destroys is the run history, which nothing rebuilds
/// from the document — the refusal text the facts row carries. The step cache is
/// deliberately untouched: an ADR-0122 entry is content-addressed and shared by
/// whatever builds the same step, so it is not this Kind's to lose.
///
/// Without this arm, `destroy_one` refused — loudly, which is the one thing that
/// worked in this Kind's wiring: «cmd::kinds says it has teardown but
/// `destroy_one` has no arm for it».
pub(crate) fn remove_for_replace(plan: &str) -> Result<()> {
    let store = PipelineStore::open(state_root())?;
    let (namespace, name) = manifest::split_plan_name(plan);
    store.remove(namespace, name).map_err(Error::from)
}

/// Whether a pipeline of this name exists in that namespace, and what it has
/// run — the `PRESENT`/`STATUS` columns of `stack ls` and `plan`.
///
/// Without this arm `presence()` fell through to `("?", "unsupported kind")`,
/// which is what `stack ls -f examples/pipeline/pipeline.yaml` printed. The two
/// tests that guard that column only cover `Presence::Declarative`, so a
/// `Presence::Registry` row with no arm says «unsupported» in silence.
///
/// The status is the last run's result, or «never run» — never «idle»: a blank
/// or zero-valued column would read as a pipeline that has been given work and
/// had none to do.
pub(crate) fn presence_of(doc: &ManifestDoc) -> (String, String) {
    let Ok(store) = PipelineStore::open(state_root()) else {
        return ("?".into(), "-".into());
    };
    let namespace = doc
        .metadata
        .namespace
        .clone()
        .unwrap_or_else(|| "default".into());
    match store.load(&namespace, &doc.metadata.name) {
        Err(_) => ("no".into(), "-".into()),
        Ok(rec) => (
            "yes".into(),
            match super::pipeline_run::last_run(&namespace, &doc.metadata.name) {
                Some(r) => super::po::tf(
                    "last run {result}, {n} step(s)",
                    &[("result", &r.result), ("n", &rec.steps.len().to_string())],
                ),
                None => super::po::tf(
                    "never run, {n} step(s)",
                    &[("n", &rec.steps.len().to_string())],
                ),
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(yaml: &str) -> ManifestDoc {
        serde_yaml::from_str(yaml).unwrap()
    }

    const BASE: &str = "apiVersion: core.delonix.io/v1beta1\nkind: Pipeline\nmetadata: { name: web, namespace: production }\nspec:\n";

    fn spec_of_yaml(rest: &str) -> Result<PipelineSpec> {
        manifest::spec_of(&doc(&format!("{BASE}{rest}")))
    }

    /// D1: a Pipeline with nothing to propose to does not load at all — the
    /// field is required, so the refusal comes from the deserializer itself.
    #[test]
    fn a_pipeline_without_propose_is_refused() {
        let e = spec_of_yaml(
            "  mode: native\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: t, run: echo ok }]\n",
        );
        assert!(e.is_err(), "a Pipeline with no propose must not load");
    }

    /// D8: a tag is refused in `attached` and accepted in `native`.
    #[test]
    fn attached_requires_a_digest_and_native_does_not() {
        let steps = "  steps: [{ name: t, image: 'alpine:3.19', run: echo ok }]\n  propose: { to: GitOpsSource/production }\n";
        let attached = spec_of_yaml(&format!(
            "  mode: attached\n  source: {{ url: 'ssh://git@h/r', ref: refs/heads/main }}\n{steps}"
        ))
        .unwrap();
        assert!(validate("web", &attached).is_err(), "a tag in attached");

        let native = spec_of_yaml(&format!(
            "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n{steps}"
        ))
        .unwrap();
        validate("web", &native).expect("a tag is tolerated in native");
    }

    /// D5: `secretEnv` is refused BY NAME, so the message says what to write
    /// instead rather than leaving the key silently unread.
    #[test]
    fn a_secret_in_a_variable_is_refused_by_name() {
        let s = spec_of_yaml(
            "  mode: native\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: t, run: echo ok, secretEnv: { TOKEN: ci-token } }]\n  propose: { to: GitOpsSource/production }\n",
        )
        .unwrap();
        let e = validate("web", &s).unwrap_err().to_string();
        assert!(e.contains("secretFiles"), "names the replacement: {e}");
        assert!(e.contains("/run/secrets"), "names the path: {e}");
    }

    /// D11: a ref pattern is refused, and the message says when it arrives.
    #[test]
    fn a_ref_pattern_is_refused() {
        let s = spec_of_yaml(
            "  mode: native\n  source: { url: 'file:///r', ref: 'refs/pull/*/head' }\n  steps: [{ name: t, run: echo ok }]\n  propose: { to: GitOpsSource/production }\n",
        )
        .unwrap();
        assert!(validate("web", &s).is_err(), "a ref pattern in v1");
    }

    /// A cycle is named, not merely reported: the member list is what lets
    /// somebody fix a twelve-step pipeline without bisecting it.
    #[test]
    fn a_cycle_is_refused_and_its_members_are_named() {
        let s = spec_of_yaml(
            "  mode: native\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: a, needs: [b] }, { name: b, needs: [a] }, { name: c }]\n  propose: { to: GitOpsSource/production }\n",
        )
        .unwrap();
        let e = validate("web", &s).unwrap_err().to_string();
        // The MEMBER LIST, not the whole sentence: a substring test against the
        // message body matches the ' c' of the word «cycle» itself and accuses a
        // step that is not in it. Assert on the part the message names.
        let members = e
            .rsplit_once("cycle: ")
            .expect("the message names the members")
            .1;
        assert_eq!(members, "a \u{2192} b", "the cycle is a and b, not c: {e}");
    }

    /// A `needs` that names nothing is refused — the defect a graph silently
    /// ordering around a typo would hide.
    #[test]
    fn a_needs_that_names_nothing_is_refused() {
        let s = spec_of_yaml(
            "  mode: native\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: a, needs: [tset] }, { name: test }]\n  propose: { to: GitOpsSource/production }\n",
        )
        .unwrap();
        let e = validate("web", &s).unwrap_err().to_string();
        assert!(e.contains("tset"), "names the missing step: {e}");
    }

    /// D4: `propose.as` defaults to `release`, and the dry-run shows it, so
    /// nobody has to read this ADR to find out what an absent field did.
    #[test]
    fn propose_as_defaults_to_release_and_the_dry_run_shows_it() {
        let d = doc(&format!("{BASE}  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: t, run: echo ok }}]\n  propose: {{ to: GitOpsSource/production }}\n"));
        let out = serde_yaml::to_string(&spec_with_defaults(&d).unwrap()).unwrap();
        assert!(out.contains("release"), "{out}");
    }
}
