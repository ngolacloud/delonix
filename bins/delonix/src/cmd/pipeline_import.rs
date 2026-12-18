//! `delonix pipeline import <workflow.yml>` — ADR-0137 F7's other half.
//!
//! This translates a GitHub Actions workflow into a `kind: Pipeline` and
//! **refuses, naming each one**, every construct it cannot honour. The ADR is
//! explicit that the refusal list is the product: «it tells someone in ten
//! seconds whether their workflow fits», and «silently dropping any of them
//! would break guardrail #6».
//!
//! # Why it builds the real structs instead of writing YAML
//!
//! The document is a [`PipelineSpec`] serialized, not a string assembled here.
//! A hand-written emitter is a second description of the Pipeline schema, and
//! the two would drift — the failure `domain/kinds.rs` exists to have removed,
//! and the one this file would hit first, since every later phase of ADR-0137
//! adds a field. What it emits therefore cannot be a document the engine
//! refuses to parse.
//!
//! # What it does NOT do
//!
//! It does not apply, fetch, or look at a repository. It reads one file and
//! writes one document to stdout, so an author can read it before anything
//! touches their node.

use super::manifest::{self, ManifestDoc};
use super::pipeline::{
    container_action, Mode, PipelineSpec, ProposeSpec, StepImage, StepSpec, USES_SCHEME,
};
use delonix_model::{Error, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// The subset of a workflow this reads. `deny_unknown_fields` is deliberately
/// NOT set at the top level: a workflow carries keys this engine has no opinion
/// about (`name`, `on`, `permissions`, `concurrency`), and refusing a workflow
/// for carrying them would refuse every real workflow. What matters is refused
/// per construct, below, where the refusal can name a subject.
#[derive(Debug, Deserialize)]
struct Workflow {
    #[serde(default)]
    jobs: BTreeMap<String, Job>,
}

#[derive(Debug, Deserialize)]
struct Job {
    /// A reusable workflow. Refused: it names another file, and resolving it
    /// would make `import` a workflow loader with its own egress.
    #[serde(default)]
    uses: Option<String>,
    /// `container: image` or `container: { image: … }`. The ONE place a
    /// workflow says which image its steps run in, and this engine has no
    /// default step image yet, so without it there is nothing to write.
    #[serde(default)]
    container: Option<Container>,
    #[serde(default)]
    strategy: Option<Strategy>,
    #[serde(default)]
    services: Option<serde_yaml::Value>,
    #[serde(default)]
    steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Container {
    Image(String),
    Block {
        image: String,
        #[serde(flatten)]
        rest: BTreeMap<String, serde_yaml::Value>,
    },
}

impl Container {
    fn image(&self) -> &str {
        match self {
            Container::Image(i) => i,
            Container::Block { image, .. } => image,
        }
    }

    /// The keys beside `image:` that a Pipeline step has nowhere to put.
    fn extras(&self) -> Vec<&str> {
        match self {
            Container::Image(_) => Vec::new(),
            Container::Block { rest, .. } => rest.keys().map(String::as_str).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Strategy {
    #[serde(default)]
    matrix: Option<serde_yaml::Value>,
}

#[derive(Debug, Deserialize)]
struct Step {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    uses: Option<String>,
    #[serde(default)]
    with: BTreeMap<String, serde_yaml::Value>,
    #[serde(default)]
    env: Option<serde_yaml::Value>,
    #[serde(default, rename = "if")]
    condition: Option<String>,
    #[serde(default, rename = "working-directory")]
    working_directory: Option<String>,
    #[serde(default, rename = "continue-on-error")]
    continue_on_error: Option<serde_yaml::Value>,
}

fn refuse(what: String) -> Error {
    Error::Invalid(what)
}

/// An Actions expression. PURE.
///
/// `${{ … }}` is the whole expression language — contexts, functions and all —
/// and this engine has none of it. A value carrying one is refused BY NAME
/// rather than passed through: passed through, `${{ github.sha }}` would reach
/// a step as six literal characters and a shell would expand `$` into
/// something, which is a wrong answer dressed as a working one.
pub(crate) fn has_expression(text: &str) -> bool {
    text.contains("${{")
}

/// Whether a `uses:` names the checkout action, whatever ref it is pinned to.
/// PURE.
///
/// Measured on this repository's own eight workflows (2026-12-17): of the 41
/// jobs, 38 reach for `actions/checkout` as their first step. It is the single
/// most common step in a real workflow, and it is the one step a Pipeline
/// needs NONE of: `source:` resolves the repository and the ref to a commit
/// and checks it out into the workspace before the first step runs. Without
/// this arm the author reads a true but useless sentence about node runtimes
/// and marketplace egress; what they need to be told is to delete the step.
///
/// The owner's name and the ref are both ignored on purpose: `actions/checkout`
/// is pinned by digest in any workflow that passes its own supply-chain gate,
/// and a refusal that only recognised `@v4` would miss every pinned copy.
pub(crate) fn checkout_action(uses: &str) -> bool {
    let name = uses.split('@').next().unwrap_or(uses);
    name.eq_ignore_ascii_case("actions/checkout")
}

/// The step name a Pipeline will accept, from the one a workflow wrote. PURE.
///
/// A Pipeline step name becomes part of a pod name, so it is lowercase,
/// hyphen-separated and nothing else. A workflow's `name: Run the unit tests`
/// is a sentence; `run-the-unit-tests` is what can name a pod. An empty result
/// (a name of punctuation alone) falls back to the position, because a step
/// with no usable name still has to be referred to.
pub(crate) fn step_name(name: Option<&str>, position: usize) -> String {
    let slug: String = name
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    let mut out = String::with_capacity(slug.len());
    let mut last_dash = false;
    for c in slug.chars() {
        if c == '-' && last_dash {
            continue;
        }
        last_dash = c == '-';
        out.push(c);
    }
    if out.is_empty() {
        format!("step-{position}")
    } else {
        out
    }
}

/// `delonix pipeline import` — translate, or refuse by name.
#[allow(clippy::too_many_arguments)] // each argument is one flag of the verb
pub(crate) fn import(
    file: &Path,
    job: Option<&str>,
    name: Option<&str>,
    namespace: &str,
    source_url: &str,
    git_ref: &str,
    propose_to: &str,
) -> Result<()> {
    let raw = std::fs::read_to_string(file)?;
    let workflow: Workflow = serde_yaml::from_str(&raw).map_err(|e| {
        refuse(super::po::tf(
            "{file} is not a workflow this can read: {why}",
            &[
                ("file", &file.display().to_string()),
                ("why", &e.to_string()),
            ],
        ))
    })?;

    let (job_id, job) = pick_job(&workflow, job, file)?;
    let steps = translate(job, job_id)?;

    // The apiVersion comes from the Kind TABLE and is not written here. A
    // literal was, for one measurement: `ci.delonix.io/v1beta1` looked right
    // and the engine answered «unknown apiVersion», so `import` would have
    // emitted a document only `import` believed in. The table is the one place
    // a Kind is described (`domain/kinds.rs`), and a Kind that moves domain
    // moves this with it.
    let facts = super::kinds::facts(super::kinds::PIPELINE).ok_or_else(|| {
        Error::Invalid(super::po::t("kind: Pipeline is not in the Kind table").to_string())
    })?;
    let doc = ManifestDoc {
        api_version: facts.api_version.into(),
        kind: super::kinds::PIPELINE.into(),
        metadata: manifest::Metadata {
            name: name.unwrap_or(job_id).to_string(),
            namespace: Some(namespace.to_string()),
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
        },
        spec: serde_yaml::to_value(PipelineSpec {
            // `native` and not `attached`: `attached` means the forge keeps the
            // pull request while the node executes, which needs the F6
            // credential that is still gated on the egress spike. An import
            // that wrote `attached` would emit a document whose own phase has
            // not landed.
            mode: Mode::Native,
            source: super::gitops::SourceSpec {
                url: source_url.to_string(),
                git_ref: git_ref.to_string(),
                path: String::new(),
                interval: "60s".into(),
                secret_ref: None,
                known_hosts_ref: None,
                signed_commits_required: false,
                trusted_keys_ref: None,
            },
            forge: None,
            workspace: None,
            steps,
            propose: ProposeSpec {
                to: propose_to.to_string(),
                // D4's default, written out rather than left to serde: the
                // emitted document is what an author reads, and a field that
                // decides what a run PROPOSES should not be invisible in it.
                r#as: "release".into(),
            },
            observe: None,
            safety: None,
            retention: None,
        })
        .map_err(|e| Error::Invalid(e.to_string()))?,
    };
    // Serialized from the doc, so what is printed is what the engine parses,
    // then PRUNED. `manifest::to_yaml` materializes every default on purpose
    // (`kubectl --dry-run` style: it shows what WOULD be applied), and that is
    // the wrong shape here — this document is for a person to read, adjust and
    // own, and sixty lines of `null` would bury the three that came from their
    // workflow.
    let value = serde_yaml::to_value(&doc).map_err(|e| Error::Invalid(e.to_string()))?;
    print!(
        "{}",
        serde_yaml::to_string(&prune(value)).map_err(|e| Error::Invalid(e.to_string()))?
    );
    Ok(())
}

/// Which job to translate, or a refusal naming the choice.
///
/// One job is the only case with no question. Several jobs in one workflow run
/// on separate runners that share nothing but artifacts, while a Pipeline's
/// steps share ONE workspace — so folding them together would change what the
/// author wrote, quietly. Named instead, with the ids to pick from.
fn pick_job<'a>(
    workflow: &'a Workflow,
    wanted: Option<&str>,
    file: &Path,
) -> Result<(&'a str, &'a Job)> {
    let ids: Vec<&str> = workflow.jobs.keys().map(String::as_str).collect();
    if let Some(id) = wanted {
        return workflow
            .jobs
            .get_key_value(id)
            .map(|(k, v)| (k.as_str(), v))
            .ok_or_else(|| {
                Error::NotFound(super::po::tf(
                    "job '{job}' in {file} — it has {ids}",
                    &[
                        ("job", id),
                        ("file", &file.display().to_string()),
                        ("ids", &ids.join(", ")),
                    ],
                ))
            });
    }
    match ids.as_slice() {
        [] => Err(refuse(super::po::tf(
            "{file} declares no jobs",
            &[("file", &file.display().to_string())],
        ))),
        [one] => Ok((one, &workflow.jobs[*one])),
        many => Err(refuse(super::po::tf(
            "{file} has {n} jobs ({ids}) — a Pipeline's steps share ONE workspace while a workflow's jobs run on separate runners, so pick one with --job",
            &[
                ("file", &file.display().to_string()),
                ("n", &many.len().to_string()),
                ("ids", &many.join(", ")),
            ],
        ))),
    }
}

/// The job's steps as a Pipeline's, or the first refusal.
fn translate(job: &Job, job_id: &str) -> Result<Vec<StepSpec>> {
    if let Some(uses) = &job.uses {
        return Err(refuse(super::po::tf(
            "job '{job}' calls the reusable workflow '{uses}' — import reads ONE file and resolves nothing, so the called workflow is imported on its own (ADR-0137 F7)",
            &[("job", job_id), ("uses", uses)],
        )));
    }
    if job
        .strategy
        .as_ref()
        .and_then(|s| s.matrix.as_ref())
        .is_some()
    {
        return Err(refuse(super::po::tf(
            "job '{job}' has a strategy.matrix — a Pipeline runs its steps once, and expanding a matrix here would invent a pipeline per combination that nothing would keep in step with the workflow (ADR-0137 F7)",
            &[("job", job_id)],
        )));
    }
    if job.services.is_some() {
        return Err(refuse(super::po::tf(
            "job '{job}' has services: — those are containers the runner starts beside the step, and a Pipeline step is one Job; declare them as a kind: Pod the pipeline's GitOpsSource applies (ADR-0137 F7)",
            &[("job", job_id)],
        )));
    }
    let Some(container) = &job.container else {
        return Err(refuse(super::po::tf(
            // `po::tf` substitutes `{key}` from its pairs and is NOT a format
            // macro, so braces doubled for Rust's sake reach the reader as
            // `{{ image: … }}`. Measured here, after this ADR's part ten had
            // already recorded the same mistake: the example is a PARAMETER.
            "job '{job}' runs on the hosted runner image — this engine has no default step image, so write `container: {example}` on the job and import it again (ADR-0137 F7)",
            &[("job", job_id), ("example", "{ image: <reference> }")],
        )));
    };
    if let Some(extra) = container.extras().first() {
        return Err(refuse(super::po::tf(
            "job '{job}': container.{field} has nowhere to go in a Pipeline step — only the image is read (ADR-0137 F7)",
            &[("job", job_id), ("field", extra)],
        )));
    }
    if has_expression(container.image()) {
        return Err(refuse(super::po::tf(
            "job '{job}': container.image '{image}' carries an Actions expression — this engine has no expression language, so the value would reach the step as it is written (ADR-0137 F7)",
            &[("job", job_id), ("image", container.image())],
        )));
    }
    if job.steps.is_empty() {
        return Err(refuse(super::po::tf(
            "job '{job}' has no steps",
            &[("job", job_id)],
        )));
    }

    let mut out: Vec<StepSpec> = Vec::new();
    for (position, step) in job.steps.iter().enumerate() {
        let name = step_name(step.name.as_deref(), position);
        let named = |what: &str| {
            refuse(super::po::tf(
                "job '{job}', step '{step}': {what}",
                &[("job", job_id), ("step", &name), ("what", what)],
            ))
        };
        if let Some(condition) = &step.condition {
            return Err(named(&super::po::tf(
                "if: '{expr}' is an Actions expression, and this engine has none — a step runs when every step it needs succeeded, and nothing else (ADR-0137 F7)",
                &[("expr", condition)],
            )));
        }
        if step.env.is_some() {
            return Err(named(super::po::t(
                "env: is refused — a value a step reads arrives as a file under /run/secrets, named in secretFiles, or as a with: input to a container action (ADR-0137 D5)",
            )));
        }
        if step.continue_on_error.is_some() {
            return Err(named(super::po::t(
                "continue-on-error has no meaning here — a failed step fails the run, which is what makes the run's result worth reading (ADR-0137 D1)",
            )));
        }
        // A workflow's steps are SEQUENTIAL. A Pipeline runs its steps in
        // `needs` order and is free to order the rest, so a flat list would
        // lose the one thing the workflow was certain about. Each step
        // therefore needs the one before it, which reproduces the sequence
        // exactly and says why in the document itself.
        let needs = out.last().map(|s| vec![s.name.clone()]).unwrap_or_default();
        let step_spec = match (&step.uses, &step.run) {
            (Some(_), Some(_)) => {
                return Err(named(super::po::t(
                    "has both uses: and run: — a workflow step is one or the other",
                )));
            }
            (Some(uses), None) => {
                if checkout_action(uses) {
                    return Err(named(&super::po::tf(
                        "uses '{uses}' checks the source out, which a Pipeline has already done: its source: block resolves the repository and the ref and checks that commit out before the first step runs — delete the step (ADR-0137 F7)",
                        &[("uses", uses)],
                    )));
                }
                if container_action(uses).is_none() {
                    return Err(named(&super::po::tf(
                        "uses '{uses}' is not a container action — this engine runs `uses: {scheme}<reference>` and nothing else; a JavaScript action needs a node runtime in the image and the marketplace egress a confined site has not got (ADR-0137 F7)",
                        &[("uses", uses), ("scheme", USES_SCHEME)],
                    )));
                }
                let mut with = BTreeMap::new();
                for (key, value) in &step.with {
                    let text = match value {
                        serde_yaml::Value::String(s) => s.clone(),
                        serde_yaml::Value::Bool(b) => b.to_string(),
                        serde_yaml::Value::Number(n) => n.to_string(),
                        other => {
                            return Err(named(&super::po::tf(
                                "with.{key} is a {kind} — a container action reads each input from ONE variable, so a list or a mapping has nowhere to go",
                                &[("key", key), ("kind", yaml_kind(other))],
                            )));
                        }
                    };
                    if has_expression(&text) {
                        return Err(named(&super::po::tf(
                            "with.{key} carries an Actions expression — this engine has no expression language, so the value would reach the action as it is written (ADR-0137 F7)",
                            &[("key", key)],
                        )));
                    }
                    with.insert(key.clone(), text);
                }
                StepSpec {
                    name,
                    image: None,
                    run: None,
                    needs,
                    secret_files: Vec::new(),
                    secret_env: None,
                    cache: Vec::new(),
                    scan: None,
                    admit: None,
                    publish: None,
                    release: None,
                    produces: None,
                    uses: Some(uses.clone()),
                    with,
                }
            }
            (None, Some(run)) => {
                if has_expression(run) {
                    return Err(named(super::po::t(
                        "run: carries an Actions expression — this engine has no expression language, so the value would reach the shell as it is written (ADR-0137 F7)",
                    )));
                }
                if let Some(dir) = &step.working_directory {
                    return Err(named(&super::po::tf(
                        "working-directory '{dir}' is per STEP, and a Pipeline's source.path is per pipeline — write `cd {dir} && …` in run:, which is what the runner does (ADR-0137 F7)",
                        &[("dir", dir)],
                    )));
                }
                StepSpec {
                    name,
                    image: Some(StepImage::Reference(container.image().to_string())),
                    run: Some(run.clone()),
                    needs,
                    secret_files: Vec::new(),
                    secret_env: None,
                    cache: Vec::new(),
                    scan: None,
                    admit: None,
                    publish: None,
                    release: None,
                    produces: None,
                    uses: None,
                    with: BTreeMap::new(),
                }
            }
            (None, None) => {
                return Err(named(super::po::t(
                    "has neither uses: nor run: — there is nothing to translate",
                )));
            }
        };
        out.push(step_spec);
    }
    Ok(out)
}

/// The same document without what says nothing: a `null`, an empty sequence or
/// an empty mapping. PURE, and recursive.
///
/// Not `skip_serializing_if` on the structs themselves, deliberately: those are
/// what `stack plan -o yaml` renders through, where materializing every default
/// IS the feature, and what the published schema is generated from. Pruning
/// here keeps the two readers apart without giving either a second struct to
/// disagree with.
pub(crate) fn prune(value: serde_yaml::Value) -> serde_yaml::Value {
    use serde_yaml::Value;
    match value {
        Value::Mapping(m) => Value::Mapping(
            m.into_iter()
                .map(|(k, v)| (k, prune(v)))
                .filter(|(_, v)| !says_nothing(v))
                .collect(),
        ),
        Value::Sequence(s) => Value::Sequence(s.into_iter().map(prune).collect()),
        other => other,
    }
}

/// Whether a pruned value carries no information. PURE.
///
/// An empty STRING is kept: `path: ''` is a real answer to «which directory of
/// the repository», and dropping it would make the document say «unset» where
/// the author may want to see the root named.
fn says_nothing(value: &serde_yaml::Value) -> bool {
    use serde_yaml::Value;
    match value {
        Value::Null => true,
        Value::Sequence(s) => s.is_empty(),
        Value::Mapping(m) => m.is_empty(),
        _ => false,
    }
}

/// What a value IS, for a refusal that has to name it. PURE.
///
/// Written out and not derived from `Debug`: `format!("{v:?}")` on a sequence
/// prints its contents, so a refusal built from it read «with.k is not a scalar
/// (sequence [number» — a message that leaks the formatter into the sentence.
fn yaml_kind(value: &serde_yaml::Value) -> &'static str {
    use serde_yaml::Value;
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Sequence(_) => "list",
        Value::Mapping(_) => "mapping",
        Value::Tagged(_) => "tagged value",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import_of(yaml: &str) -> Result<String> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ci.yml");
        std::fs::write(&file, yaml).unwrap();
        let workflow: Workflow = serde_yaml::from_str(yaml).map_err(|e| refuse(e.to_string()))?;
        let (id, job) = pick_job(&workflow, None, &file)?;
        let steps = translate(job, id)?;
        serde_yaml::to_string(&steps).map_err(|e| refuse(e.to_string()))
    }

    const JOB: &str = "jobs: { a: { runs-on: x, container: alpine:3, steps: ";

    /// A workflow's steps are SEQUENTIAL, and a Pipeline runs its steps in
    /// `needs` order and is free to order the rest. A flat list would lose the
    /// one thing the workflow was certain about, so each step needs the one
    /// before it.
    #[test]
    fn the_order_a_workflow_was_certain_about_becomes_a_needs_chain() {
        let yaml = format!("{JOB}[{{name: One, run: a}}, {{name: Two, run: b}}, {{run: c}}] }} }}");
        let out = import_of(&yaml).expect("three steps");
        let steps: Vec<StepSpec> = serde_yaml::from_str(&out).unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["one", "two", "step-2"], "{out}");
        assert!(steps[0].needs.is_empty(), "the first needs nothing");
        assert_eq!(steps[1].needs, ["one"]);
        assert_eq!(steps[2].needs, ["two"]);
    }

    /// A Pipeline step name becomes part of a pod name, so a workflow's
    /// sentence has to become something that can name one — and a step with no
    /// usable name still has to be referable to.
    #[test]
    fn a_step_name_becomes_one_a_pod_can_be_named_after() {
        assert_eq!(
            step_name(Some("Run the unit tests"), 0),
            "run-the-unit-tests"
        );
        assert_eq!(step_name(Some("Build & Push!"), 0), "build-push");
        assert_eq!(step_name(Some("  spaced  out  "), 0), "spaced-out");
        assert_eq!(step_name(Some("***"), 3), "step-3", "punctuation alone");
        assert_eq!(step_name(None, 7), "step-7");
    }

    /// `${{ … }}` is the whole expression language, and this engine has none.
    /// Passed through, it would reach a shell that expands `$` into something,
    /// which is a wrong answer dressed as a working one.
    #[test]
    fn an_expression_is_refused_wherever_it_appears() {
        for (yaml, needle) in [
            (
                format!("{JOB}[{{name: T, run: 'echo ${{{{ github.sha }}}}'}}] }} }}"),
                "run: carries an Actions expression",
            ),
            (
                format!(
                    "{JOB}[{{name: T, uses: 'docker://a:1', with: {{k: '${{{{ secrets.X }}}}'}}}}] }} }}"
                ),
                "with.k carries an Actions expression",
            ),
            (
                "jobs: { a: { runs-on: x, container: 'img:${{ github.sha }}', steps: [{run: a}] } }"
                    .to_string(),
                "container.image",
            ),
        ] {
            let e = import_of(&yaml).expect_err(&yaml).to_string();
            assert!(e.contains(needle), "{yaml}\n got: {e}");
        }
        assert!(has_expression("a ${{ b }} c"));
        assert!(!has_expression("a $b c") && !has_expression("${not}"));
    }

    /// Each construct this cannot honour is named with its SUBJECT — the ADR
    /// calls the refusal list the honest product, and a refusal that does not
    /// say which job or which step is not one.
    #[test]
    fn every_construct_it_cannot_honour_names_its_subject() {
        for (yaml, needle) in [
            (
                "jobs: { a: { uses: ./.github/workflows/r.yml } }",
                "reusable workflow",
            ),
            (
                "jobs: { a: { runs-on: x, container: alpine:3, strategy: { matrix: { go: [1] } }, steps: [{run: a}] } }",
                "strategy.matrix",
            ),
            (
                "jobs: { a: { runs-on: x, container: alpine:3, services: { db: { image: p } }, steps: [{run: a}] } }",
                "services:",
            ),
            (
                "jobs: { a: { runs-on: ubuntu-latest, steps: [{run: a}] } }",
                "no default step image",
            ),
            (
                "jobs: { a: { runs-on: x, container: { image: alpine:3, options: --cpus 2 }, steps: [{run: a}] } }",
                "container.options",
            ),
            (
                "jobs: { a: { runs-on: x, container: alpine:3, steps: [] } }",
                "no steps",
            ),
        ] {
            let e = import_of(yaml).expect_err(yaml).to_string();
            assert!(e.contains(needle), "{yaml}\n got: {e}");
            assert!(e.contains("job 'a'"), "names the job: {e}");
        }
    }

    /// The step-level refusals, each naming the step it is about.
    #[test]
    fn a_step_this_cannot_translate_is_refused_by_name() {
        for (step, needle) in [
            ("{name: T, run: a, if: 'x'}", "if:"),
            ("{name: T, run: a, env: {K: v}}", "env: is refused"),
            (
                "{name: T, run: a, continue-on-error: true}",
                "continue-on-error",
            ),
            (
                "{name: T, uses: actions/setup-node@v4}",
                "not a container action",
            ),
            ("{name: T, uses: actions/checkout@v4}", "delete the step"),
            ("{name: T, run: a, working-directory: sub}", "per STEP"),
            (
                "{name: T, uses: 'docker://a:1', with: {k: [1]}}",
                "is a list",
            ),
            ("{name: T}", "neither uses: nor run:"),
            (
                "{name: T, run: a, uses: 'docker://a:1'}",
                "both uses: and run:",
            ),
        ] {
            let yaml = format!("{JOB}[{step}] }} }}");
            let e = import_of(&yaml).expect_err(step).to_string();
            assert!(e.contains(needle), "{step}\n got: {e}");
            assert!(e.contains("step 't'"), "names the step: {e}");
        }
    }

    /// Several jobs run on separate runners that share nothing but artifacts,
    /// while a Pipeline's steps share ONE workspace. Folding them together
    /// would change what the author wrote, quietly.
    #[test]
    fn several_jobs_are_a_choice_and_not_a_silent_merge() {
        let yaml = "jobs:\n  a: { runs-on: x, container: i:1, steps: [{run: a}] }\n  b: { runs-on: x, container: i:1, steps: [{run: b}] }\n";
        let e = import_of(yaml).expect_err("two jobs").to_string();
        assert!(e.contains("has 2 jobs (a, b)"), "{e}");
        assert!(e.contains("--job"), "says how to choose: {e}");
        // And naming one translates it alone.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ci.yml");
        std::fs::write(&file, yaml).unwrap();
        let workflow: Workflow = serde_yaml::from_str(yaml).unwrap();
        let (id, job) = pick_job(&workflow, Some("b"), &file).expect("job b");
        assert_eq!(id, "b");
        assert_eq!(translate(job, id).unwrap()[0].run.as_deref(), Some("b"));
        // A job that is not there names the ones that are.
        let e = pick_job(&workflow, Some("c"), &file)
            .expect_err("no job c")
            .to_string();
        assert!(e.contains("a, b"), "{e}");
    }

    /// The emitted document is for a person to read. `manifest::to_yaml`
    /// materializes every default on purpose; here that would bury the three
    /// lines that came from the workflow under sixty that did not.
    #[test]
    fn what_says_nothing_is_pruned_and_an_empty_string_is_not() {
        let value: serde_yaml::Value = serde_yaml::from_str(
            "a: null\nb: []\nc: {}\nd: ''\ne: 0\nf: false\ng: { h: null, i: 1 }\n",
        )
        .unwrap();
        assert_eq!(
            serde_yaml::to_string(&prune(value)).unwrap(),
            "d: ''\ne: 0\nf: false\ng:\n  i: 1\n"
        );
    }

    /// `actions/checkout` is the one step a Pipeline needs none of, and the one
    /// almost every real workflow opens with. The generic "not a container
    /// action" sentence is true of it and tells the author nothing they can
    /// act on; this says what to do, and says it whatever ref the action is
    /// pinned to.
    #[test]
    fn the_checkout_step_is_refused_by_what_it_does_not_by_its_runtime() {
        for pin in [
            "actions/checkout@v4",
            "actions/checkout@11d5960a326750d5838078e36cf38b85af677262",
            "ACTIONS/Checkout@v5",
            "actions/checkout",
        ] {
            assert!(checkout_action(pin), "{pin} is the checkout action");
            let e = import_of(&format!("{JOB}[{{uses: '{pin}'}}] }} }}"))
                .expect_err("the checkout step is refused")
                .to_string();
            assert!(
                e.contains("source:") && e.contains("delete the step"),
                "{pin}: {e}"
            );
            assert!(
                !e.contains("node runtime"),
                "{pin} must not get the JavaScript-action sentence: {e}"
            );
        }
        // A different JavaScript action still gets the general refusal: this
        // arm is about what checkout DOES, not about narrowing the other one.
        for other in ["actions/setup-node@v4", "actions/checkout-files@v1"] {
            assert!(
                !checkout_action(other),
                "{other} is not the checkout action"
            );
            let e = import_of(&format!("{JOB}[{{uses: '{other}'}}] }} }}"))
                .expect_err("refused as not a container action")
                .to_string();
            assert!(e.contains("is not a container action"), "{other}: {e}");
        }
    }
}
