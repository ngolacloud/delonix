//! `delonix pipeline run` — ADR-0137, phase **F2**: the executor.
//!
//! One run checks the pipeline's `source` out into an ephemeral workspace, runs
//! its steps in `needs` order, records the run, and removes what it made. Nothing
//! stays resident and nothing is applied (D1): a run that succeeds says so and
//! proposes nothing yet, because the release record it would propose is F4.
//!
//! **A step is a `kind: Job` (D2).** Each one is written as a Job document named
//! `<pipeline>-<run>-<step>` (D7), lowered by [`super::job::lower_job`] and
//! created by the Pod executor the Job already uses, so `get jobs`-era readers
//! (`ps`, `logs`) see a real workload while it runs. Its secrets arrive by the
//! Pod's own `envFrom` + `secretFiles: true`, as files under `/run/secrets` (D5):
//! no new code for either, which is what D2 and D5 promised.
//!
//! **The cache is the ADR-0122 store, not its mechanism** (decided by the owner
//! on 2026-12-15). An entry lives in the same `build-cache` directory, is
//! published the same way (a temporary directory, a `committed` marker, one
//! rename) and expires through the same `system prune`. What it holds is a COPY
//! of the workspace after the step, keyed by everything the step's result
//! depends on. The overlay of the build — where the step's upper IS the entry —
//! would need the Pod's rootfs to stack the previous steps' entries, and the
//! code that writes a container's lowers lives in `delonix-oci`; it would also
//! carry a step's writes outside `/workspace` into the next step, whatever image
//! that one runs.
//!
//! **The key** chains, in this order: [`CACHE_FORMAT`], the image's local id
//! (content, not the tag that named it), the `run` text, the step's working
//! directory, the sorted names of its `secretFiles`, and the content hash of the
//! workspace as the step receives it. A secret's VALUE is not in the key: a
//! rotated token must not invalidate every step that names it, and a key derived
//! from a secret would publish a hash of it.
//!
//! **The trigger (F3)** is a `delonix-pipeline-<ns>.<name>.timer` whose fire
//! runs `pipeline run --if-moved` once and exits: the pass fetches the ref and
//! stops there when the last recorded run already ran that commit, so a timer
//! every minute adds a run per PUSH, not per minute. `suspend` is a marker
//! beside the runs that the pass honours before it fetches; a run asked for by
//! hand is refused while it is there, because a person who typed `run` and got
//! exit 0 with nothing run would read it as a green run.
//!
//! **The scan step (F4a, D6)** judges an image against this node's advisories
//! and runs nothing. A finding at or above `failOn` fails it, and so does a
//! database that could not have found one: the embedded placeholder, a feed
//! with nothing for the image's release or frozen upstream, and a feed synced
//! longer ago than [`super::scan::FEED_STALE_AFTER_DAYS`]. *No findings* and
//! *nothing to find with* never render the same, because under `failOn` the
//! second would be a green run that deploys. A scan is never cached: the same
//! image judged tomorrow, against tomorrow's feed, is a different answer.
//!
//! **A refused step is recorded, not thrown.** A step whose image the pull's
//! admission refuses, or whose container this node's RuntimePolicy refuses, is
//! a Failed step with the refusal as its reason; the steps that need it are
//! skipped and the run is written like any other failed run. The refusal is
//! the same on the next fire, so it is the commit's result, not an accident of
//! the moment. Anything else that stops a step before it runs — a registry that
//! does not answer, a full disk — still ends the run without a record, so the
//! next fire of the timer tries the commit again.
//!
//! **What F4a does not do**, each named rather than skipped: building an image
//! (`image: {build}`), `admit`, `publish` and the release record are F4b (a step
//! with any of those keys is already refused by the parser); `observe` is F5;
//! the forge is F6. Steps run one after another, in a topological order —
//! `needs` decides the order and what is skipped, not parallelism.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use delonix_model::{Error, Result};
use delonix_node::{generate_id, now_unix};
use delonix_state::PipelineStore;
use serde::{Deserialize, Serialize};

use super::kinds as k;
use super::manifest::{self, ManifestDoc};
use super::pipeline::{PipelineSpec, StepSpec};
use super::util::state_root;

/// The cache entries this executor writes, linked first into every key so that
/// no build key can ever match one and no pipeline key can match a build's.
pub(crate) const CACHE_FORMAT: &str = "CACHE:pipeline-v1";

/// Where a step's workspace is mounted, and where its process starts.
pub(crate) const WORKSPACE_MOUNT: &str = "/workspace";

/// D7: how many runs are kept when `retention.runs` is not written — the
/// number the ADR's own example uses.
pub(crate) const DEFAULT_RETENTION_RUNS: u32 = 50;

/// The labels a step's containers carry. Not under `delonix.io/`: that prefix
/// is reserved for the engine and dropped from a document's labels with a
/// warning, and these travel through the Job's `metadata.labels`.
pub(crate) const PIPELINE_LABEL: &str = "pipeline.delonix.io/name";
pub(crate) const RUN_LABEL: &str = "pipeline.delonix.io/run";
pub(crate) const STEP_LABEL: &str = "pipeline.delonix.io/step";

/// The member name of a step's single container: the container is
/// `<pod>-step`.
const STEP_MEMBER: &str = "step";

/// Written into a cache entry last, before the rename that publishes it: an
/// entry without it was cut short and is never used (the build's rule, #815).
const COMMITTED: &str = "committed";

/// The secret values shorter than this are not searched for line by line in a
/// multi-line secret — a PEM key's lines are long, and replacing every short
/// line would blank the log. The WHOLE value is always redacted, whatever its
/// length.
const MIN_REDACTED_LINE: usize = 8;

/// How one step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum StepStatus {
    Succeeded,
    Failed,
    /// A step it `needs` did not succeed, so it did not run.
    Skipped,
}

/// Whether the cache answered for a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CacheUse {
    Hit,
    Miss,
    /// The step never got as far as looking: it was skipped.
    None,
}

/// One step of a recorded run (D7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StepRecord {
    pub name: String,
    /// The image as written.
    pub image: String,
    /// The local image id the step ran on — what the cache key holds.
    #[serde(default)]
    pub image_id: Option<String>,
    /// F4b: the registry MANIFEST digest a `publish` step reported, and the
    /// reference it published under. `None` for every other kind of step.
    ///
    /// Not `image_id`: that is the config digest, which identifies the image to
    /// this node, and the manifest digest is what identifies it to anything
    /// that pulls it. `push_to_registry` builds the OCI manifest at push time
    /// (`to_oci_manifest` keeps the same blobs, so the id is unchanged and
    /// «only the manifest digest differs»), so the two are different strings
    /// and a release record that named the id would name something no registry
    /// can serve.
    #[serde(default)]
    pub published: Option<String>,
    pub status: StepStatus,
    /// `None` when the step never ran, or when its code is unknown (it timed
    /// out and was stopped).
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub cache: CacheUse,
    /// Why it failed or was skipped, in a sentence.
    #[serde(default)]
    pub reason: Option<String>,
}

/// One run, as `<root>/pipelines/<ns>.<name>/runs/<run-id>.json` holds it (D7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunRecord {
    pub run_id: String,
    pub namespace: String,
    pub pipeline: String,
    pub commit: String,
    pub started_unix: u64,
    pub finished_unix: u64,
    /// `succeeded` or `failed`.
    pub result: String,
    pub steps: Vec<StepRecord>,
}

/// `<root>/pipelines/<ns>.<name>` — the directory beside the record file that
/// the store's [`PipelineStore::remove`] takes down with the record.
fn pipeline_dir(root: &Path, namespace: &str, name: &str) -> PathBuf {
    root.join("pipelines").join(format!("{namespace}.{name}"))
}

fn runs_dir(root: &Path, namespace: &str, name: &str) -> PathBuf {
    pipeline_dir(root, namespace, name).join("runs")
}

/// The pod (and so the Job) name of one step of one run (D7).
pub(crate) fn step_pod_name(pipeline: &str, run: &str, step: &str) -> String {
    format!("{pipeline}-{run}-{step}")
}

/// The steps in an order where each comes after everything it `needs`, the
/// document order kept otherwise. F1's validation refused cycles and unknown
/// names, so the order always exists.
pub(crate) fn run_order(steps: &[StepSpec]) -> Vec<usize> {
    let mut done: BTreeSet<&str> = BTreeSet::new();
    let mut order = Vec::with_capacity(steps.len());
    let mut left: Vec<usize> = (0..steps.len()).collect();
    while !left.is_empty() {
        let Some(pos) = left
            .iter()
            .position(|&i| steps[i].needs.iter().all(|n| done.contains(n.as_str())))
        else {
            // Unreachable after validation; never loop forever on a bad record.
            order.append(&mut left);
            break;
        };
        let i = left.remove(pos);
        done.insert(steps[i].name.as_str());
        order.push(i);
    }
    order
}

/// Where a step's process starts: the workspace, or `source.path` inside it.
/// `.` and an empty path both mean the repository's root.
pub(crate) fn step_workdir(path: &str) -> String {
    let p = path.trim_matches('/');
    if p.is_empty() || p == "." {
        WORKSPACE_MOUNT.to_string()
    } else {
        format!("{WORKSPACE_MOUNT}/{}", p.trim_start_matches("./"))
    }
}

/// The cache key of a step: see the module documentation for what it chains
/// and why a secret's value is not part of it.
pub(crate) fn step_key(
    image_id: &str,
    run: &str,
    workdir: &str,
    secret_files: &[String],
    with: &BTreeMap<String, String>,
    workspace_hash: &str,
) -> String {
    use super::build::hash_link;
    let mut secrets: Vec<&str> = secret_files.iter().map(String::as_str).collect();
    secrets.sort_unstable();
    secrets.dedup();
    let mut h = hash_link("", CACHE_FORMAT);
    h = hash_link(&h, &format!("IMAGE:{image_id}"));
    h = hash_link(&h, &format!("RUN:{run}"));
    h = hash_link(&h, &format!("WORKDIR:{workdir}"));
    h = hash_link(&h, &format!("SECRETS:{}", secrets.join(",")));
    // F7: a container action has no `run:`, so WITHOUT this a cache entry is
    // keyed by its image and the workspace alone — and two steps running the
    // SAME action image with different `with:` inputs would key identically,
    // making the second a cache hit that replays the first one's result. A
    // `BTreeMap` so the order an author wrote them in cannot change the key.
    for (key, value) in with {
        h = hash_link(&h, &format!("WITH:{key}={value}"));
    }
    hash_link(&h, &format!("WORKSPACE:{workspace_hash}"))
}

/// The log with every secret value replaced by `***`.
///
/// Longest first, so a value that contains another is replaced whole and not
/// left half-visible. A multi-line value is also searched line by line (lines
/// of at least [`MIN_REDACTED_LINE`] bytes), because a tool that prints a key
/// prints it a line at a time as often as whole.
/// The directory a container action's contract files live in, inside the run's
/// workspace. PURE.
///
/// Inside the workspace and not beside it, so the step needs ONE mount and the
/// container sees the files at a path under `GITHUB_WORKSPACE` like the hosted
/// runner does. The engine removes the whole `.delonix` directory before the
/// workspace is hashed for the next step or copied into the cache, so the
/// checkout a later step sees is byte-identical to the one it would have seen
/// without the action.
pub(crate) fn action_dir(workspace: &Path, step: &str) -> std::path::PathBuf {
    workspace.join(".delonix").join("action").join(step)
}

/// The three files the contract names, as `<variable>` and `<file name>`.
///
/// `GITHUB_OUTPUT`, `GITHUB_ENV` and `GITHUB_STEP_SUMMARY` are FILES in the
/// hosted runner, and an action appends to them; one that is missing is the
/// difference between `>> "$GITHUB_OUTPUT"` working and the shell failing on a
/// path with no directory. They are created empty.
pub(crate) const ACTION_FILES: [(&str, &str); 3] = [
    ("GITHUB_OUTPUT", "output"),
    ("GITHUB_ENV", "env"),
    ("GITHUB_STEP_SUMMARY", "summary"),
];

/// A workflow command an action wrote on stdout. PURE, and only the ones this
/// engine can act on.
///
/// `::add-mask::<value>` is the one that MATTERS: an action that computed a
/// secret says so this way, and the hosted runner redacts it from then on.
/// This engine already redacts the secrets a step declared
/// (`secretFiles`), so a mask joins that same set — a value an action asked to
/// have hidden and that then appeared in the run's log would be a leak the
/// author had explicitly tried to prevent.
///
/// `::error::`, `::warning::` and `::notice::` are SURFACED, because an action
/// that reports a problem this way and exits 0 would otherwise leave a green
/// step with the problem buried in the log.
///
/// Everything else is left in the log as the action wrote it. `::set-output`
/// and `::set-env` are deliberately not honoured: there is no expression
/// language for a later step to read them with, GitHub deprecated both, and
/// pretending to honour them would be emulation (ADR-0137's «no compatibility
/// with Actions is promised»).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Mask(String),
    Annotation(String, String),
}

/// Every workflow command on a step's stdout, in the order it was written.
/// PURE.
pub(crate) fn workflow_commands(log: &str) -> Vec<Command> {
    log.lines()
        .filter_map(|line| {
            let body = line.trim().strip_prefix("::")?;
            let (head, rest) = body.split_once("::")?;
            // `::error file=a.rs,line=1::message` — the parameters after the
            // name are the hosted runner's annotation positions, which this
            // engine has nowhere to put, so the MESSAGE is kept and they are
            // not invented into something they are not.
            let name = head.split_once(' ').map_or(head, |(n, _)| n);
            match name {
                "add-mask" if !rest.is_empty() => Some(Command::Mask(rest.to_string())),
                "error" | "warning" | "notice" => {
                    Some(Command::Annotation(name.to_string(), rest.to_string()))
                }
                _ => None,
            }
        })
        .collect()
}

/// What a container action left behind: the step's log with the contract files
/// and its annotations appended, and the values it asked to have masked.
///
/// The directory is removed here and not by the caller, so there is one place
/// that knows the files exist and one place that knows they must not outlive
/// the step — two would be a chance for the cache to keep a path the next run
/// does not expect.
fn action_result(workspace: &Path, step: &str, mut log: String) -> (String, Vec<String>) {
    let mut masks: Vec<String> = Vec::new();
    let mut annotations = String::new();
    for command in workflow_commands(&log) {
        match command {
            Command::Mask(value) => masks.push(value),
            Command::Annotation(level, message) => {
                annotations.push_str(&format!("[{level}] {message}\n"))
            }
        }
    }
    log.push_str(&annotations);
    let dir = action_dir(workspace, step);
    for (name, file) in ACTION_FILES {
        match std::fs::read_to_string(dir.join(file)) {
            Ok(body) if !body.trim().is_empty() => {
                log.push_str(&format!("== {name} ==\n{body}"));
                if !body.ends_with('\n') {
                    log.push('\n');
                }
            }
            // An empty file is the normal case and says nothing worth a line;
            // an unreadable one is reported rather than passed over, because
            // silence here reads as «the action wrote nothing».
            Ok(_) => {}
            Err(e) => log.push_str(&format!("== {name} == unreadable: {e}\n")),
        }
    }
    delonix_linux::remove_tree_mapped(&workspace.join(".delonix"));
    (log, masks)
}

pub(crate) fn redact(log: &str, secrets: &[String]) -> String {
    let mut needles: BTreeSet<&str> = BTreeSet::new();
    for s in secrets {
        let whole = s.trim_end_matches('\n');
        if !whole.is_empty() {
            needles.insert(whole);
        }
        if whole.contains('\n') {
            for line in whole.lines().map(str::trim) {
                if line.len() >= MIN_REDACTED_LINE {
                    needles.insert(line);
                }
            }
        }
    }
    let mut ordered: Vec<&str> = needles.into_iter().collect();
    ordered.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut out = log.to_string();
    for n in ordered {
        out = out.replace(n, "***");
    }
    out
}

/// The `cache:` paths of a step, refused when one could leave the workspace.
fn cache_paths(pipeline: &str, step: &StepSpec) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in &step.cache {
        let p = raw.trim().trim_end_matches('/');
        let bad = p.is_empty()
            || p.starts_with('/')
            || p.split('/')
                .any(|seg| seg == ".." || seg == "." || seg.is_empty());
        if bad {
            return Err(Error::Invalid(super::po::tf(
                "Pipeline '{name}', step '{step}': cache path '{path}' must be a relative path inside the workspace, without '..'",
                &[("name", pipeline), ("step", &step.name), ("path", raw)],
            )));
        }
        out.push(p.to_string());
    }
    Ok(out)
}

/// What F2 refuses before anything is fetched or created: a step it cannot
/// run, a name that would not fit a pod, a pipeline that has nothing to
/// propose to (D1).
fn preflight(root: &Path, namespace: &str, name: &str, spec: &PipelineSpec) -> Result<()> {
    // D1: a Pipeline never applies, so one whose GitOpsSource does not exist has
    // nothing it could ever do with what it builds. Refused, not run.
    let (kind, target) = spec
        .propose
        .to
        .split_once('/')
        .unwrap_or(("", spec.propose.to.as_str()));
    if kind != k::GITOPS_SOURCE {
        return Err(Error::Invalid(super::po::tf(
            "Pipeline '{name}': propose.to is '{to}' — it must name a GitOpsSource, as GitOpsSource/<name> (ADR-0137 D1)",
            &[("name", name), ("to", &spec.propose.to)],
        )));
    }
    if super::gitops::load_record(root, namespace, target).is_err() {
        return Err(Error::NotFound(super::po::tf(
            "GitOpsSource {ns}/{target}, which Pipeline '{name}' proposes to — a Pipeline never applies, so with nothing to propose to it does not run (ADR-0137 D1)",
            &[("name", name), ("target", target), ("ns", namespace)],
        )));
    }
    let run_len = 8;
    for s in &spec.steps {
        if s.scan.is_some() || s.admit.is_some() || s.publish.is_some() {
            // Checked at apply by `pipeline::validate`; none of a scan, an
            // admit or a publish step makes a Job, so the name-length rule
            // below does not reach them.
            continue;
        }
        // A CONTAINER ACTION names its image in the `uses:` reference, so the
        // two guards below do not reach it: it has no `image:` by construction
        // (writing one beside it is refused at apply) and no `run:` either,
        // because the action's own entrypoint IS the command. It still makes a
        // Job, so the name rules further down stay on — skipping the whole
        // step here would have exempted it from the pod-name length that a Job
        // actually has to satisfy.
        let action = s.uses.is_some();
        if !action && s.image.is_none() {
            return Err(Error::Invalid(super::po::tf(
                "Pipeline '{name}', step '{step}': no image — a default runner image arrives with phase F7, so every step names its image",
                &[("name", name), ("step", &s.name)],
            )));
        }
        // A BUILD needs no `run:`. Building IS the step's work, and running what
        // was just built is an option beside it, not a requirement — the ADR's
        // own example has a build step that only builds and a later step that
        // scans what it produced.
        //
        // This guard refused that step until phase F4b's `produces:` slice,
        // and its sentence still said «building, admit and publish arrive with
        // phase F4b» long after all three had. A guard that names a feature as
        // absent has to be revisited by whoever makes it present; this one was
        // found by writing the ADR's own example and watching it be refused.
        let builds = s
            .image
            .as_ref()
            .and_then(super::pipeline::StepImage::build)
            .is_some();
        if !action && !builds && s.run.as_deref().is_none_or(|r| r.trim().is_empty()) {
            return Err(Error::Invalid(super::po::tf(
                "Pipeline '{name}', step '{step}': no run — a step runs a command (image + run), builds one (image.build), runs a container action (uses), or judges one (scan, admit, publish)",
                &[("name", name), ("step", &s.name)],
            )));
        }
        let ok = s
            .name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !s.name.starts_with('-');
        if !ok {
            return Err(Error::Invalid(super::po::tf(
                "Pipeline '{name}', step '{step}': a step name is lowercase letters, digits and '-', because it becomes part of the Job's name",
                &[("name", name), ("step", &s.name)],
            )));
        }
        let pod = name.len() + 1 + run_len + 1 + s.name.len() + 1 + STEP_MEMBER.len();
        if pod > 63 {
            return Err(Error::Invalid(super::po::tf(
                "Pipeline '{name}', step '{step}': the step's container would be named with {n} characters and a name takes at most 63 — shorten the pipeline or the step name",
                &[("name", name), ("step", &s.name), ("n", &pod.to_string())],
            )));
        }
        cache_paths(name, s)?;
    }
    Ok(())
}

/// The step as a `kind: Job` document (D2), named `<pipeline>-<run>-<step>`
/// (D7).
///
/// `restartPolicy: Never`, written and not left to the Job's `OnFailure`
/// default: a step that fails must fail the run, and a step retried until it
/// passes would turn a red test into a hang — `job.rs` documents `Never` as the
/// way to fail once and stop.
#[allow(clippy::too_many_arguments)]
pub(crate) fn step_job(
    namespace: &str,
    pipeline: &str,
    run: &str,
    step: &StepSpec,
    image: &str,
    workdir: &str,
    workspace: &Path,
) -> Result<ManifestDoc> {
    use serde_yaml::{Mapping, Value};
    let mut container = Mapping::new();
    container.insert("name".into(), STEP_MEMBER.into());
    container.insert("image".into(), image.into());
    // A CONTAINER ACTION runs its OWN entrypoint, so `command` is not set at
    // all. That is the whole difference between a step and an action: a step is
    // a command in an image, an action is an image that already is the command.
    // `command` on a Pod container overrides the image ENTRYPOINT, so inserting
    // the usual `/bin/sh -c` here would have run an empty shell and exited 0 —
    // a green step that did nothing, the worst shape a result can take.
    if step.uses.is_none() {
        container.insert(
            "command".into(),
            Value::Sequence(vec![
                "/bin/sh".into(),
                "-c".into(),
                step.run.clone().unwrap_or_default().into(),
            ]),
        );
    } else {
        let dir = format!("{WORKSPACE_MOUNT}/.delonix/action/{}", step.name);
        let mut env: Vec<Value> = Vec::new();
        let mut var = |name: &str, value: String| {
            let mut e = Mapping::new();
            e.insert("name".into(), name.into());
            e.insert("value".into(), value.into());
            env.push(Value::Mapping(e));
        };
        // The contract those actions actually depend on, and nothing invented
        // beside it: a variable this engine cannot answer honestly
        // (`GITHUB_TOKEN`, the `GITHUB_*` event context) is ABSENT rather than
        // empty, so an action reads «not set» instead of «set to nothing».
        var("GITHUB_WORKSPACE", WORKSPACE_MOUNT.to_string());
        for (name, file) in ACTION_FILES {
            var(name, format!("{dir}/{file}"));
        }
        for (key, value) in &step.with {
            var(&super::pipeline::input_var(key), value.clone());
        }
        container.insert("env".into(), Value::Sequence(env));
    }
    container.insert("workingDir".into(), workdir.into());
    let mut mount = Mapping::new();
    mount.insert("name".into(), "workspace".into());
    mount.insert("mountPath".into(), WORKSPACE_MOUNT.into());
    container.insert(
        "volumeMounts".into(),
        Value::Sequence(vec![Value::Mapping(mount)]),
    );
    let mut spec = Mapping::new();
    if !step.secret_files.is_empty() {
        let env_from: Vec<Value> = step
            .secret_files
            .iter()
            .map(|s| {
                let mut r = Mapping::new();
                r.insert("name".into(), s.as_str().into());
                let mut e = Mapping::new();
                e.insert("secretRef".into(), Value::Mapping(r));
                Value::Mapping(e)
            })
            .collect();
        container.insert("envFrom".into(), Value::Sequence(env_from));
        // D5: as FILES under /run/secrets, never as variables.
        spec.insert("secretFiles".into(), true.into());
    }
    spec.insert("restartPolicy".into(), "Never".into());
    spec.insert(
        "containers".into(),
        Value::Sequence(vec![Value::Mapping(container)]),
    );
    let mut host_path = Mapping::new();
    host_path.insert(
        "path".into(),
        workspace.to_string_lossy().into_owned().into(),
    );
    let mut volume = Mapping::new();
    volume.insert("name".into(), "workspace".into());
    volume.insert("hostPath".into(), Value::Mapping(host_path));
    spec.insert(
        "volumes".into(),
        Value::Sequence(vec![Value::Mapping(volume)]),
    );

    let mut labels = BTreeMap::new();
    labels.insert(
        PIPELINE_LABEL.to_string(),
        format!("{namespace}.{pipeline}"),
    );
    labels.insert(RUN_LABEL.to_string(), run.to_string());
    labels.insert(STEP_LABEL.to_string(), step.name.clone());
    let doc = ManifestDoc {
        api_version: "compute.delonix.io/v1beta1".into(),
        kind: k::JOB.into(),
        metadata: manifest::Metadata {
            name: step_pod_name(pipeline, run, &step.name),
            namespace: Some(namespace.to_string()),
            labels,
            annotations: BTreeMap::new(),
        },
        spec: Value::Mapping(spec),
    };
    Ok(doc)
}

/// Removes what a run that died in the middle left behind: its steps' pods and
/// its workspace. Identified by the pipeline's label and a run id that is not
/// the current one, so it needs no bookkeeping of its own (D7). Runs under the
/// pipeline's lock, so a run in progress is never swept.
fn sweep_leftovers(root: &Path, namespace: &str, name: &str, current: &str) -> Result<()> {
    let (_, store) = super::util::open_stores()?;
    let key = format!("{namespace}.{name}");
    let mut pods: BTreeSet<String> = BTreeSet::new();
    for c in store.list()? {
        if c.labels.get(PIPELINE_LABEL) != Some(&key) {
            continue;
        }
        if c.labels.get(RUN_LABEL).map(String::as_str) == Some(current) {
            continue;
        }
        if let Some(pod) = c.labels.get(super::pod::POD_LABEL) {
            pods.insert(pod.clone());
        }
    }
    for pod in pods {
        println!(
            "{}",
            super::po::tf(
                "pipeline/{name}: removing {pod}, left by an earlier run that did not finish",
                &[("name", &key), ("pod", &pod)],
            )
        );
        super::pod::remove_pod(&pod, true)?;
    }
    let work = pipeline_dir(root, namespace, name).join("work");
    if let Ok(entries) = std::fs::read_dir(&work) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy() != current {
                delonix_linux::remove_tree_mapped(&e.path());
            }
        }
    }
    Ok(())
}

/// The local id of `reference`, pulled when it is not here yet — the same
/// resolve-or-pull a `run` takes. The id is what the cache key holds: a tag that
/// moved must not hit an entry made from the image it used to name.
fn resolve_image(images: &delonix_oci::ImageStore, reference: &str) -> Result<String> {
    super::util::resolve_or_pull(images, reference).map(|img| img.id)
}

/// `true` for a refusal — the pull's admission (`Invalid`) or this node's
/// RuntimePolicy (`PermissionDenied`, DX-7802). Those are the commit's result:
/// the same image and the same policy refuse the same way on the next fire, so
/// the step is recorded as Failed. Anything else (a registry that does not
/// answer, a full disk) is the moment's, and ends the run unrecorded so that the
/// next fire tries the commit again.
///
/// By variant, unwrapping [`Error::Coded`] (whose number the policy carries),
/// and not by [`Error::code`]: `code()` files a local EACCES (`Error::Io`)
/// under the same `DX_PERMISSION_DENIED`, and a directory the engine cannot
/// write is the moment's failure, not the commit's.
fn is_refusal(e: &Error) -> bool {
    match e {
        Error::Coded { inner, .. } => is_refusal(inner),
        Error::PermissionDenied(_) | Error::Invalid(_) => true,
        _ => false,
    }
}

/// A refused step's reason, as its record and the run's failure line show it.
fn refused(e: &Error) -> String {
    super::po::tf("refused before it ran: {why}", &[("why", &e.to_string())])
}

/// A severity as the manifest writes it.
fn severity_word(s: delonix_scanner::Severity) -> &'static str {
    match s {
        delonix_scanner::Severity::Low => "low",
        delonix_scanner::Severity::Medium => "medium",
        delonix_scanner::Severity::High => "high",
        delonix_scanner::Severity::Critical => "critical",
    }
}

/// What a scan step's database could vouch for, beside what it found — the
/// inputs of [`judge`], kept apart from the image store so the rule is tested
/// on its own.
pub(crate) struct ScanFacts<'a> {
    /// The database is the embedded placeholder, not a synced feed.
    pub placeholder: bool,
    /// No package inventory could be read from the image.
    pub no_inventory: bool,
    pub gap: Option<&'a delonix_scanner::admission::Gap>,
    /// When the feed behind the image's release (or the database) was synced.
    pub synced_unix: Option<u64>,
    pub now_unix: u64,
    /// Distinct vulnerabilities (advisory ids), as `image scan` counts them.
    pub findings: usize,
    pub worst: Option<delonix_scanner::Severity>,
    pub fail_on: delonix_scanner::Severity,
    /// The feed to sync, named in every refusal.
    pub feed: &'a str,
}

/// D6: the scan step's result — `Ok` with its summary, `Err` with why it
/// fails. Every way the database could not have found a finding fails BEFORE
/// the findings are read, because under `failOn` «no findings» from a database
/// that could not find any is a green run that deploys.
pub(crate) fn judge(f: &ScanFacts) -> std::result::Result<String, String> {
    let days = super::scan::FEED_STALE_AFTER_DAYS.to_string();
    if f.placeholder {
        return Err(super::po::tf(
            "the advisories database is the embedded placeholder, not a synced feed — it cannot find anything in this image; sync: `delonix image scan --update --feed {feed}` (ADR-0137 D6)",
            &[("feed", f.feed)],
        ));
    }
    if f.no_inventory {
        return Err(super::po::t(
            "no package inventory could be read from the image — nothing to judge it by, which is not the same as nothing found (ADR-0137 D6)",
        )
        .to_string());
    }
    if let Some(gap) = f.gap {
        return Err(super::po::tf(
            "{why} — this scan cannot vouch for the image; sync: `delonix image scan --update --feed {feed}` (ADR-0137 D6)",
            &[("why", &super::scan::gap_text(gap)), ("feed", f.feed)],
        ));
    }
    if delonix_scanner::db_is_stale(
        f.synced_unix,
        f.now_unix,
        super::scan::FEED_STALE_AFTER_DAYS,
    ) {
        return Err(match f.synced_unix {
            Some(t) => super::po::tf(
                "the advisories feed was synced {age} days ago, past the {days}-day threshold — the vulnerabilities published since are missing; sync: `delonix image scan --update --feed {feed}` (ADR-0137 D6)",
                &[
                    ("age", &(f.now_unix.saturating_sub(t) / 86_400).to_string()),
                    ("days", &days),
                    ("feed", f.feed),
                ],
            ),
            None => super::po::tf(
                "the advisories database records no sync time, so its age cannot be held to the {days}-day threshold; sync: `delonix image scan --update --feed {feed}` (ADR-0137 D6)",
                &[("days", &days), ("feed", f.feed)],
            ),
        });
    }
    let n = f.findings.to_string();
    let fail_on = severity_word(f.fail_on);
    match f.worst {
        Some(w) if w >= f.fail_on => Err(super::po::tf(
            "{n} vulnerability(ies), the worst {worst} — at or above failOn {fail_on}",
            &[("n", &n), ("worst", severity_word(w)), ("fail_on", fail_on)],
        )),
        _ => Ok(super::po::tf(
            "scanned: {n} vulnerability(ies), none at or above failOn {fail_on}",
            &[("n", &n), ("fail_on", fail_on)],
        )),
    }
}

/// Runs one scan step: the image (pulled if it is not here, through the pull's
/// admission), its inventory, this node's advisories, and [`judge`]. The outer
/// `Err` is the moment's failure (see [`is_refusal`]); the inner one is the
/// step's.
fn scan_step(
    images: &delonix_oci::ImageStore,
    root: &Path,
    scan: &super::pipeline::ScanStep,
    now: u64,
    image: &str,
) -> Result<(Option<String>, std::result::Result<String, String>)> {
    use delonix_scanner::admission;
    let img = match super::util::resolve_or_pull(images, image) {
        Ok(img) => img,
        Err(e) if is_refusal(&e) => return Ok((None, Err(refused(&e)))),
        Err(e) => return Err(e),
    };
    // Checked at apply; a record written by an older binary is refused here
    // rather than read as `high`.
    let fail_on = delonix_scanner::Severity::parse(&scan.fail_on).ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "scan.failOn is '{value}' — one of low, medium, high, critical (ADR-0137 D6)",
            &[("value", &scan.fail_on)],
        ))
    })?;
    let (sbom, release) = match delonix_scanner::extract_sbom_with_release(images, &img) {
        Ok(v) => v,
        Err(e) => {
            let e = Error::from(e);
            if !admission::is_nothing_to_scan(&e) {
                return Err(e);
            }
            (Vec::new(), None)
        }
    };
    let (db, prov) = admission::load_advisories(root)?;
    let findings = db.scan(&sbom, release.as_deref());
    let cov = admission::coverage(
        &db,
        &prov,
        release.as_deref(),
        admission::has_distro_packages(&sbom),
    );
    let feed = release.as_deref().map_or_else(
        || delonix_scanner::distro::feed_url("<Distro>"),
        delonix_scanner::distro::feed_url,
    );
    let verdict = judge(&ScanFacts {
        placeholder: prov.placeholder(),
        no_inventory: sbom.is_empty(),
        gap: cov.gap.as_ref(),
        synced_unix: cov.feed.map(|f| f.synced_unix).or(prov.synced_unix),
        now_unix: now,
        // Counted as the report counts them: one CVE in two packages (musl and
        // musl-utils) is one vulnerability, not two.
        findings: findings
            .iter()
            .map(|f| f.id.as_str())
            .collect::<BTreeSet<_>>()
            .len(),
        worst: findings.iter().map(|f| f.severity).max(),
        fail_on,
        feed: &feed,
    });
    Ok((Some(img.id), verdict))
}

/// `${commit}` → the commit this run is building. The only placeholder the
/// engine substitutes today; `pipeline::validate` refuses any other by name,
/// so nothing unknown reaches here to be silently left as written.
pub(crate) fn substitute(text: &str, commit: &str) -> String {
    text.replace("${commit}", commit)
}

/// The `image: { build: … }` step (ADR-0137 F4b) — «reusing `kind: Image`».
///
/// Calls `build::build_from_spec`, the SAME function `image::apply` calls for
/// a `kind: Image` with a `build:` block. A second build path would be a
/// second set of answers to what `noCache`, `platform` and `target` mean, and
/// the pipeline's answer would drift from the Kind's without anything failing.
///
/// `context` and `file` are joined onto the run's ephemeral workspace and
/// never used as given: a build whose context could be an absolute path on the
/// node would build from something the checked-out source does not contain,
/// which is a supply-chain hole dressed as a convenience. `validate` already
/// refuses `/` and `..`; this is the second half of the same rule, where it
/// cannot be bypassed by a spec that reached the store before the rule
/// existed.
/// Resolves `<name>@${digest}` to what the producing step actually built.
///
/// The WHOLE token becomes the digest, not `<name>@<digest>`: this node's image
/// store resolves a tag or an id, and `web@sha256:<id>` is neither — the `@`
/// form a registry uses names a MANIFEST digest, and a local build has produced
/// a config digest. So `produces:` names an artefact and the engine hands the
/// later step the identifier that resolves, which is the whole reason
/// `${digest}` is not substituted into text.
///
/// Anything that is not that shape comes back unchanged. A reference to an
/// artefact whose step did not record a digest also comes back unchanged, and
/// that cannot happen through `needs` — the dependent step is skipped before it
/// runs — so the fallback is the honest one: the step fails on a reference it
/// cannot resolve rather than on an empty string.
fn resolve_produced(text: &str, produced: &std::collections::BTreeMap<String, String>) -> String {
    super::pipeline::produced_artefact(text)
        .and_then(|a| produced.get(a))
        .cloned()
        .unwrap_or_else(|| text.to_string())
}

fn build_step(
    workspace: &Path,
    build: &super::pipeline::BuildStep,
    commit: &str,
) -> (Option<String>, std::result::Result<String, String>) {
    let context = workspace.join(build.context.as_deref().unwrap_or("."));
    let file = match &build.file {
        Some(f) => context.join(f),
        None => super::build::default_build_file(&context),
    };
    let tag = substitute(&build.tag, commit);
    let args = super::build::parse_build_args(&build.build_args);
    let secrets = match super::build::parse_build_secrets(&[]) {
        Ok(s) => s,
        Err(e) => return (None, Err(e.to_string())),
    };
    let platform = match build
        .platform
        .as_deref()
        .map(super::build::parse_platform)
        .transpose()
    {
        Ok(p) => p,
        Err(e) => return (None, Err(e.to_string())),
    };
    match super::build::build_from_spec(
        &context,
        &file,
        &tag,
        &args,
        !build.no_cache,
        &secrets,
        platform.as_deref(),
        build.target.as_deref(),
        super::build::BuildNet::Default,
    ) {
        Ok(img) => {
            let id = img.short_id();
            (
                Some(img.id),
                Ok(super::po::tf(
                    "built {tag} ({id})",
                    &[("tag", &tag), ("id", &id)],
                )),
            )
        }
        Err(e) => (None, Err(e.to_string())),
    }
}

/// The `admit` step (ADR-0137 F4b): «the REAL admission, before any apply».
///
/// Judged by `policy::enforce`, which is the CLI's door onto `gate::decide` —
/// **the single point `delonix-node-api` and `delonix-cri` already share**.
/// Reusing it rather than re-deriving the rules is the whole value of the
/// step: a pipeline that said «admitted» from its own copy of the rules and
/// was then refused at apply would be worse than having no step at all,
/// because it would be a green run that lied.
///
/// A node with NO runtime policy **refuses the step** instead of passing it.
/// `enforce` is deliberately permissive there — «no policy = no ceiling» is
/// right for a `container run`, which the operator typed — but a pipeline step
/// whose entire purpose is to say «this image passed admission» cannot report
/// success when nothing judged it. That is the accepted-then-meaningless shape
/// this engine keeps removing, and here it would be printed as a pass.
///
/// `admit.against` names the Kind and not a choice: there is one
/// `<root>/policy.json` per node and `SecurityPolicy` carries no name, so the
/// verdict line prints the path that judged, which is the only honest answer
/// to «admitted against what?».
fn admit_step(
    images: &delonix_oci::ImageStore,
    root: &Path,
    image: &str,
) -> Result<(Option<String>, std::result::Result<String, String>)> {
    let img = match super::util::resolve_or_pull(images, image) {
        Ok(img) => img,
        Err(e) if is_refusal(&e) => return Ok((None, Err(refused(&e)))),
        Err(e) => return Err(e),
    };
    if super::policy::load(root)?.is_none() {
        return Ok((
            Some(img.id),
            Err(super::po::tf(
                "no runtime policy on this node ({path}) — an admit step cannot report a pass when nothing judged the image (ADR-0137 F4b)",
                &[("path", &super::policy::path(root).display().to_string())],
            )),
        ));
    }
    // The same request shape the node builds for a container run, so the
    // pipeline's answer and the apply's answer come from one evaluation.
    let req = super::policy::Request::container(image, false, false);
    let verdict = match super::policy::enforce(root, "pipeline", &req) {
        Ok(()) => Ok(super::po::tf(
            "admitted by {path}",
            &[("path", &super::policy::path(root).display().to_string())],
        )),
        // NOT `refused()`: that reads «refused before it ran», which is right
        // for a step whose image could not be resolved and wrong for this one
        // — the admission IS the step's work, and it ran. The policy's own
        // text already names the rule that refused, which is the sentence the
        // phase gate asks for.
        Err(e) if is_refusal(&e) => Err(e.to_string()),
        Err(e) => return Err(e),
    };
    Ok((Some(img.id), verdict))
}

/// F4b `publish by digest`: puts `publish.image` in a registry at `publish.to`
/// and reports the **manifest digest** the registry stored it under.
///
/// The push is `registry::push_to_registry`, the same function `image push`
/// calls — credentials from `delonix login`, blob mounting, the OCI manifest
/// twin and all. A second upload path would be a second set of answers to
/// «which manifest shape does this registry get», and that question already
/// cost this engine a measured incompatibility (GAP-OCI-IMG-1).
///
/// It returns the digest in the step's summary AND as the record's
/// `published`, so the release record that arrives next reads it from the run
/// rather than from a log line.
/// What a `publish` step reports back to the run loop.
///
/// A struct and not a tuple: with three fields, two of them `Option<String>`,
/// the positional form was both unreadable at the call site and refused by
/// `clippy::type_complexity`. Naming them is the fix the lint asks for.
struct Published {
    /// The local image id the push read. `None` when the image did not resolve.
    image_id: Option<String>,
    /// The registry's manifest digest. `None` unless the push succeeded.
    digest: Option<String>,
    /// The step's verdict: its summary, or the sentence that says why it failed.
    verdict: std::result::Result<String, String>,
}

fn publish_step(
    images: &delonix_oci::ImageStore,
    publish: &super::pipeline::PublishStep,
    commit: &str,
    image: &str,
) -> Result<Published> {
    let img = match super::util::resolve_or_pull(images, image) {
        Ok(img) => img,
        Err(e) if is_refusal(&e) => {
            return Ok(Published {
                image_id: None,
                digest: None,
                verdict: Err(refused(&e)),
            })
        }
        Err(e) => return Err(e),
    };
    let to = substitute(&publish.to, commit);
    match delonix_oci::registry::push_to_registry(images, image, &to) {
        Ok(digest) => {
            let summary = super::po::tf(
                "published {to} ({digest})",
                &[("to", &to), ("digest", &digest)],
            );
            Ok(Published {
                image_id: Some(img.id),
                digest: Some(digest),
                verdict: Ok(summary),
            })
        }
        // A registry that refuses the upload is this step's verdict, not the
        // run's crash: the step failed, the record says why, and the steps that
        // need it are skipped. An error that is NOT a refusal (no route to the
        // host, a broken store) still stops the run — it is not a judgement
        // about this image.
        //
        // `push_to_registry` answers with `delonix_oci::Error`; it is converted
        // FIRST, because `is_refusal` reads the engine's own error kinds and
        // the two enums are distinct types with the same name.
        Err(e) => {
            let e: Error = e.into();
            if is_refusal(&e) {
                Ok(Published {
                    image_id: Some(img.id),
                    digest: None,
                    verdict: Err(e.to_string()),
                })
            } else {
                Err(e)
            }
        }
    }
}

/// The values of every key of the named secrets — what [`redact`] removes.
fn secret_values(root: &Path, names: &BTreeSet<&str>) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let store = delonix_state::SecretStore::open(root)?;
    let mut out = Vec::new();
    for n in names {
        let s = store.load(n).map_err(|_| {
            Error::NotFound(super::po::tf(
                "secret '{name}', named in secretFiles",
                &[("name", n)],
            ))
        })?;
        out.extend(s.data.into_values());
    }
    Ok(out)
}

/// The cache entry of `key`, when one was published whole.
fn cached_entry(key: &str) -> Option<PathBuf> {
    let entry = super::build::build_cache_dir().join(key);
    (entry.join(COMMITTED).exists() && entry.join("workspace").is_dir()).then_some(entry)
}

/// Publishes the workspace after a step that succeeded, and its log, under
/// `key`. A failure to publish costs the entry, never the run.
fn publish_entry(key: &str, workspace: &Path, log: &str) {
    let cache = super::build::build_cache_dir();
    let entry = cache.join(key);
    if entry.join(COMMITTED).exists() {
        return;
    }
    let tmp = cache.join(format!(".{key}.{}.tmp", std::process::id()));
    delonix_linux::remove_tree_mapped(&tmp);
    if std::fs::create_dir_all(&tmp).is_err() {
        return;
    }
    let ok = super::build::copy_tree(workspace, &tmp.join("workspace"))
        && std::fs::write(tmp.join("log"), log).is_ok()
        && std::fs::write(tmp.join(COMMITTED), b"1").is_ok()
        && std::fs::rename(&tmp, &entry).is_ok();
    if !ok {
        delonix_linux::remove_tree_mapped(&tmp);
    }
}

/// Replaces the workspace with the cached one. The entry's mtime is stamped:
/// `system prune` expires entries by when they were last used.
fn restore_entry(entry: &Path, workspace: &Path) -> Result<String> {
    delonix_linux::remove_tree_mapped(workspace);
    if !super::build::copy_tree(&entry.join("workspace"), workspace) {
        return Err(Error::Invalid(super::po::tf(
            "could not restore the cached workspace from {path}",
            &[("path", &entry.display().to_string())],
        )));
    }
    let _ = std::fs::write(entry.join(COMMITTED), b"1");
    Ok(std::fs::read_to_string(entry.join("log")).unwrap_or_default())
}

/// `cache:` (the step's warm directories): copied INTO the workspace before a
/// step that missed, when the workspace does not already have them, and saved
/// back after it succeeds. Kept per pipeline and per step, beside the run
/// history, so a changed source still builds on a warm `target/`.
fn warm_dir(root: &Path, namespace: &str, name: &str, step: &str) -> PathBuf {
    pipeline_dir(root, namespace, name).join("warm").join(step)
}

fn warm_restore(warm: &Path, workspace: &Path, paths: &[String]) {
    for p in paths {
        let (from, to) = (warm.join(p), workspace.join(p));
        if from.is_dir() && !to.exists() {
            let _ = super::build::copy_tree(&from, &to);
        }
    }
}

fn warm_save(warm: &Path, workspace: &Path, paths: &[String]) {
    for p in paths {
        let (from, to) = (workspace.join(p), warm.join(p));
        if from.is_dir() {
            delonix_linux::remove_tree_mapped(&to);
            let _ = super::build::copy_tree(&from, &to);
        }
    }
}

/// The bytes under `p`, for the `workspace.size` ceiling.
fn tree_bytes(p: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(p)
        .map(|rd| rd.flatten().map(|e| tree_bytes(&e.path())).sum())
        .unwrap_or(0)
}

/// Creates the step's Job, waits for its container to exit (or for the run's
/// deadline), reads its log, and removes the Job. Returns the exit code
/// (`None`: stopped at the deadline) and the log.
fn run_job(doc: &ManifestDoc, deadline: Option<Instant>) -> Result<(Option<i32>, String)> {
    let pod_name = doc.metadata.name.clone();
    let lowered = super::job::lower_job(doc)?;
    let created = super::pod::apply(std::slice::from_ref(&lowered));
    let (images, store) = super::util::open_stores()?;
    let member = format!("{pod_name}-{STEP_MEMBER}");
    let outcome = created.and_then(|()| {
        let id = super::util::find(&store, &member)?.id;
        loop {
            let mut c = super::util::find(&store, &id)?;
            super::container::reconcile_with_diagnostics(&store, &mut c);
            if c.status.is_terminal() {
                return super::container::wait_for_exit(&store, &id, &|| false)
                    .map(|code| (Some(code), id));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok((None, id));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    let result = match outcome {
        Ok((code, id)) => {
            let log = read_log(&images, &store, &id);
            Ok((code, log))
        }
        Err(e) => Err(e),
    };
    // D7: the run removes its own Jobs, whatever happened to them.
    let _ = super::pod::remove_pod(&pod_name, true);
    result
}

fn read_log(images: &delonix_oci::ImageStore, store: &delonix_state::Store, id: &str) -> String {
    let Ok(c) = super::util::find(store, id) else {
        return String::new();
    };
    let p = c
        .log_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| images.root().join("containers").join(&c.id).join("log"));
    delonix_node::container_log::read_backlog(&p)
        .map(|(buf, _)| String::from_utf8_lossy(&buf).into_owned())
        .unwrap_or_default()
}

/// The marker `delonix pipeline suspend` leaves beside the runs. It is not in
/// the spec on purpose (the same choice as `gitops suspend`): stopping the
/// runs during an incident must not need a commit to the very repository whose
/// commits are being run.
pub(crate) fn suspend_marker(root: &Path, namespace: &str, name: &str) -> PathBuf {
    pipeline_dir(root, namespace, name).join("suspended")
}

/// What a pass with `--if-moved` does with the commit it fetched.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Moved {
    /// No run of this commit is recorded: run it.
    Run,
    /// The last recorded run ran this very commit, with this result. A failed
    /// run is NOT retried by the timer: the same commit fails the same way, and
    /// a retry every interval would bury the one run worth reading under copies
    /// of it. `pipeline run` without the flag runs it again.
    AlreadyRun { run_id: String, result: String },
}

/// [`Moved`] for a fetched commit against the last recorded run.
pub(crate) fn moved(last: Option<&RunRecord>, commit: &str) -> Moved {
    match last {
        Some(r) if r.commit == commit => Moved::AlreadyRun {
            run_id: r.run_id.clone(),
            result: r.result.clone(),
        },
        _ => Moved::Run,
    }
}

/// `delonix pipeline run` — one run, then exit. `if_moved` is the timer's
/// pass: a suspended pipeline, a run already in progress and a ref that has
/// not moved since the last run each end it with exit 0 and a line that says
/// which, because the timer has nobody to answer and a failed unit for an
/// ordinary «nothing to do» would bury a real failure in `systemctl --failed`.
pub fn run(namespace: &str, name: &str, if_moved: bool) -> Result<()> {
    let root = state_root();
    let store = PipelineStore::open_existing(root.clone())?.ok_or_else(|| {
        Error::from(delonix_state::Error::NoSuchPipeline(format!(
            "{namespace}/{name}"
        )))
    })?;
    let rec = store.load(namespace, name).map_err(Error::from)?;
    // F1 validated these bytes when it stored them; parsing them again (and not
    // the manifest) is what keeps the executor from running a graph F1 did not
    // approve.
    let spec: PipelineSpec = serde_json::from_value(rec.spec.clone())
        .map_err(|e| Error::Invalid(format!("pipeline {namespace}/{name}: {e}")))?;
    super::pipeline::validate(name, &spec)?;
    let who = format!("{namespace}/{name}");
    if suspend_marker(&root, namespace, name).exists() {
        if !if_moved {
            return Err(Error::Conflict(super::po::tf(
                "pipeline {ns}/{name} is suspended — `delonix pipeline resume {name} -n {ns}` lifts it",
                &[("ns", namespace), ("name", name)],
            )));
        }
        println!(
            "{}",
            super::po::tf(
                "pipeline/{ns}.{name}: suspended — nothing fetched (`delonix pipeline resume {name} -n {ns}` lifts it)",
                &[("ns", namespace), ("name", name)],
            )
        );
        delonix_node::events::emit(&root, "pipeline", "skip", &who, &who, Some("suspended"));
        return Ok(());
    }
    preflight(&root, namespace, name, &spec)?;

    let dir = pipeline_dir(&root, namespace, name);
    std::fs::create_dir_all(&dir)?;
    let Some(_lock) = super::gitops::try_lock(&dir.join("run.lock"))? else {
        if if_moved {
            println!(
                "{}",
                super::po::tf(
                    "pipeline/{ns}.{name}: a run is already going — this pass skipped",
                    &[("ns", namespace), ("name", name)],
                )
            );
            delonix_node::events::emit(&root, "pipeline", "skip", &who, &who, Some("locked"));
            return Ok(());
        }
        return Err(Error::Conflict(super::po::tf(
            "pipeline {ns}/{name} is already running — one run at a time",
            &[("ns", namespace), ("name", name)],
        )));
    };

    let run_id = generate_id().chars().take(8).collect::<String>();
    sweep_leftovers(&root, namespace, name, &run_id)?;

    let fetched =
        super::gitops::fetch_source(&root, &dir.join("source"), &spec.source, namespace, name)?;
    let commit = fetched.commit.clone();
    let short = &commit[..commit.len().min(12)];
    if if_moved {
        let last = list_runs(&runs_dir(&root, namespace, name)).pop();
        if let Moved::AlreadyRun { run_id, result } = moved(last.as_ref(), &commit) {
            println!(
                "{}",
                super::po::tf(
                    "pipeline/{ns}.{name}: {gitref} is still at {commit}, which run {run} already ran ({result}) — nothing to do",
                    &[
                        ("ns", namespace),
                        ("name", name),
                        ("gitref", &spec.source.git_ref),
                        ("commit", short),
                        ("run", &run_id),
                        ("result", &result),
                    ],
                )
            );
            return Ok(());
        }
    }

    let workspace = dir.join("work").join(&run_id);
    let started_unix = now_unix();
    if let Err(e) = fetched.checkout(&workspace) {
        delonix_linux::remove_tree_mapped(&workspace);
        return Err(e);
    }
    println!(
        "{}",
        super::po::tf(
            "pipeline/{ns}.{name}: run {run} of {commit}, {n} step(s)",
            &[
                ("ns", namespace),
                ("name", name),
                ("run", &run_id),
                ("commit", short),
                ("n", &spec.steps.len().to_string()),
            ],
        )
    );

    let outcome = execute(&root, namespace, name, &spec, &run_id, &workspace, &commit);
    delonix_linux::remove_tree_mapped(&workspace);
    let (steps, log) = outcome?;

    let failed: Vec<&StepRecord> = steps
        .iter()
        .filter(|s| s.status == StepStatus::Failed)
        .collect();
    let record = RunRecord {
        run_id: run_id.clone(),
        namespace: namespace.to_string(),
        pipeline: name.to_string(),
        commit: commit.clone(),
        started_unix,
        finished_unix: now_unix(),
        result: if failed.is_empty() {
            "succeeded".into()
        } else {
            "failed".into()
        },
        steps: steps.clone(),
    };
    write_run(&root, &record, &log)?;
    let keep = spec
        .retention
        .as_ref()
        .map(|r| r.runs)
        .unwrap_or(DEFAULT_RETENTION_RUNS);
    trim_runs(&runs_dir(&root, namespace, name), keep);

    if let Some(f) = failed.first() {
        return Err(Error::Runtime {
            context: "pipeline",
            message: super::po::tf(
                "pipeline/{ns}.{name}: run {run} failed at step '{step}': {why} — the log is {log}",
                &[
                    ("ns", namespace),
                    ("name", name),
                    ("run", &run_id),
                    ("step", &f.name),
                    ("why", f.reason.as_deref().unwrap_or("-")),
                    (
                        "log",
                        &runs_dir(&root, namespace, name)
                            .join(format!("{run_id}.log"))
                            .display()
                            .to_string(),
                    ),
                ],
            ),
        });
    }
    let hits = steps.iter().filter(|s| s.cache == CacheUse::Hit).count();
    let released = record_releases(&root, &spec, &record)?;
    println!(
        "{}",
        super::po::tf(
            "pipeline/{ns}.{name}: run {run} succeeded, {hits} of {n} step(s) from the cache — {proposed}",
            &[
                ("ns", namespace),
                ("name", name),
                ("run", &run_id),
                ("hits", &hits.to_string()),
                ("n", &steps.len().to_string()),
                ("proposed", &released),
            ],
        )
    );
    observe(&root, namespace, name, &spec, started_unix)
}

/// F5 — the single end-to-end state: waits until the `GitOpsSource` the run
/// proposed to reports a pass that **changed nothing**, which is the plan being
/// empty.
///
/// It READS what the source recorded and never runs a pass of its own: a second
/// writer on one stack is exactly what `DX-1601` exists to prevent, and a
/// pipeline that reconciled the source it is watching would be applying, which
/// D1 forbids outright.
///
/// Three states and three different answers, because the whole point of the
/// phase is that «landed» and «we cannot tell» must not read the same:
///
/// * a `synced` pass with `changed: Some(false)` that ran after this one — the
///   plan is empty and the run is green;
/// * a pass that refused — the run is red, carrying the pass's own sentence,
///   which already names the resource;
/// * nothing conclusive before the timeout — the run is red and says what the
///   last pass was, including `changed: None`, which is «that pass predates the
///   field» and not «nothing changed».
fn observe(
    root: &Path,
    namespace: &str,
    name: &str,
    spec: &PipelineSpec,
    // The run's own start: a pass that finished BEFORE the run began cannot be
    // the pass that applied what this run proposed.
    started_unix: u64,
) -> Result<()> {
    let Some(obs) = &spec.observe else {
        return Ok(());
    };
    let timeout = super::gitops::parse_duration(
        obs.timeout
            .as_deref()
            .unwrap_or(super::pipeline::OBSERVE_DEFAULT_TIMEOUT),
        "observe.timeout",
    )?;
    let soak = match obs.soak.as_deref() {
        Some(t) => super::gitops::parse_duration(t, "observe.soak")?,
        None => 0,
    };
    // A soak measures that the state PERSISTED. If the source has no timer,
    // nothing re-checks it, so what persists is one observation and not a
    // reconciled state — said out loud rather than left for the operator to
    // work out from a green run.
    if soak > 0 {
        if let Ok(rec) = super::gitops::load_record(root, namespace, &obs.gitops_source) {
            if !rec.spec.sync.automated {
                println!(
                    "  {}",
                    super::po::tf(
                        "gitops/{ns}/{who} has no timer: the soak watches a state nothing is re-checking (sync.automated is false)",
                        &[("ns", namespace), ("who", &obs.gitops_source)],
                    )
                );
            }
        }
    }
    observe_until(
        root,
        namespace,
        name,
        &obs.gitops_source,
        timeout,
        soak,
        started_unix,
    )
}

/// [`observe`]'s wait, with the window already in seconds.
///
/// Split out so the three outcomes can be tested without sleeping: the bounds
/// `parse_duration` enforces start at 15s, which is right for a real wait and
/// far too long for a test of what the wait CONCLUDES.
fn observe_until(
    root: &Path,
    namespace: &str,
    name: &str,
    source: &str,
    timeout: u64,
    // How long the plan must stay empty CONTINUOUSLY. Zero is the behaviour
    // before ADR-0143's soak: green at the first empty plan.
    soak: u64,
    started_unix: u64,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let who = format!("{namespace}/{source}");
    println!(
        "  {}",
        super::po::tf(
            "observing gitops/{who} until its plan is empty (up to {timeout}s)",
            &[("who", &who), ("timeout", &timeout.to_string())],
        )
    );
    if soak > 0 {
        println!(
            "  {}",
            super::po::tf(
                "and until it has stayed empty for {soak}s without interruption (ADR-0143)",
                &[("soak", &soak.to_string())],
            )
        );
    }
    // When the plan was FIRST seen empty in an unbroken run of observations.
    // Reset by anything that is not «synced with an empty plan», because a soak
    // that totalled up empty moments would go green for a source that flapped.
    let mut empty_since: Option<Instant> = None;
    let mut restarts: u32 = 0;
    let mut last: Option<super::gitops::PassStatus>;
    loop {
        let st = super::gitops::last_pass(root, namespace, source);
        if let Some(st) = &st {
            if st.at_unix >= started_unix {
                if st.result == "synced" && st.changed == Some(false) {
                    let since = *empty_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(soak) {
                        println!(
                            "  {}",
                            super::po::tf(
                                "gitops/{who}: plan empty at {commit}",
                                &[
                                    ("who", &who),
                                    ("commit", st.commit.as_deref().unwrap_or("-")),
                                ],
                            )
                        );
                        if soak > 0 {
                            println!(
                                "  {}",
                                super::po::tf(
                                    "gitops/{who}: it stayed empty for {soak}s",
                                    &[("who", &who), ("soak", &soak.to_string())],
                                )
                            );
                        }
                        return Ok(());
                    }
                } else if empty_since.take().is_some() {
                    // It HAD been empty and no longer is: the soak restarts.
                    // Counted rather than merely reset, because «it went green
                    // after flapping twice» and «it was empty throughout» are
                    // different answers and the timeout message says which.
                    restarts += 1;
                    println!(
                        "  {}",
                        super::po::tf(
                            "gitops/{who}: the plan is no longer empty — the soak restarts",
                            &[("who", &who)],
                        )
                    );
                }
                if st.result != "synced" {
                    return Err(Error::Runtime {
                        context: "pipeline",
                        message: super::po::tf(
                            "pipeline/{ns}.{name}: gitops/{who} {result} what this run proposed: {why}",
                            &[
                                ("ns", namespace),
                                ("name", name),
                                ("who", &who),
                                ("result", &st.result),
                                ("why", &st.message),
                            ],
                        ),
                    });
                }
            }
        }
        last = st;
        if Instant::now() >= deadline {
            break;
        }
        // A file read, so the interval costs nothing worth saving; the pass it
        // waits for runs on the GitOpsSource's own timer, not on this one.
        std::thread::sleep(Duration::from_secs(OBSERVE_POLL_SECS));
    }
    let (seen, plan) = match &last {
        None => (
            super::po::t("no pass recorded").to_string(),
            super::po::t("unknown").to_string(),
        ),
        Some(st) => (
            super::po::tf(
                "{result} at {at}",
                &[("result", &st.result), ("at", &st.at_unix.to_string())],
            ),
            match st.changed {
                Some(true) => super::po::t("it applied a change").to_string(),
                Some(false) => super::po::t("empty").to_string(),
                // The field arrived with F5: a status written before it says
                // nothing about its plan, and silence is not «empty».
                None => super::po::t("unknown (the pass predates the field)").to_string(),
            },
        ),
    };
    // Two different failures, and saying them with one sentence was a lie the
    // soak's own test caught: a run whose plan DID go empty and whose soak
    // simply had not elapsed was told «did not reach an empty plan», which
    // sends the operator to look at a plan that was fine.
    //
    // The sentence BELOW is deliberately silent about the soak. Found by
    // running it: a run whose source had no pass at all since the run started
    // was told «plan empty, soak 20s not met (empty for 0s at the end)» — three
    // claims, of which the only true one is that nothing qualified. When no
    // qualifying pass was ever seen the soak is beside the point, and naming it
    // sends the reader to shorten a window that was never the obstacle.
    if soak > 0 && (empty_since.is_some() || restarts > 0) {
        let held = empty_since.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        return Err(Error::Runtime {
            context: "pipeline",
            message: super::po::tf(
                "pipeline/{ns}.{name}: gitops/{who} reached an empty plan but did not hold it for {soak}s within {timeout}s — empty for {held}s at the end, restarted {restarts} time(s)",
                &[
                    ("ns", namespace),
                    ("name", name),
                    ("who", &who),
                    ("soak", &soak.to_string()),
                    ("timeout", &timeout.to_string()),
                    ("held", &held.to_string()),
                    ("restarts", &restarts.to_string()),
                ],
            ),
        });
    }
    Err(Error::Runtime {
        context: "pipeline",
        message: super::po::tf(
            "pipeline/{ns}.{name}: gitops/{who} did not reach an empty plan within {timeout}s — last pass {seen}, plan {plan}",
            &[
                ("ns", namespace),
                ("name", name),
                ("who", &who),
                ("timeout", &timeout.to_string()),
                ("seen", &seen),
                ("plan", &plan),
            ],
        ),
    })
}

/// How often `observe` reads the GitOpsSource's recorded status. A file read,
/// so this is not a cost worth tuning; it is short enough that a run is not
/// still sleeping long after the pass landed.
const OBSERVE_POLL_SECS: u64 = 5;

/// D4: appends the run's release records, and returns the sentence that says
/// what was proposed.
///
/// A release is recorded only for a step that **published a digest**: the
/// record is named by that digest (guard 1), so a step whose publish failed, or
/// that carries `release:` without one, has nothing to record. `validate`
/// already refuses `release:` away from a publish step, so reaching here with
/// none means the publish did not succeed, and the run would have failed first.
///
/// Writing the record IS the proposal (D1: the pipeline never applies). What
/// the named `GitOpsSource` does with it — resolving a pinned release reference
/// at apply, and writing the digest into the stack revision history, D4's
/// guards 2 and 3 — is the next phase, and the sentence says so rather than
/// implying the artefact is live.
fn record_releases(root: &Path, spec: &PipelineSpec, run: &RunRecord) -> Result<String> {
    let mut done: Vec<String> = Vec::new();
    let mut again: Vec<String> = Vec::new();
    for step in &spec.steps {
        let Some(release) = step.release.as_deref() else {
            continue;
        };
        let Some(sr) = run.steps.iter().find(|r| r.name == step.name) else {
            continue;
        };
        let (Some(digest), StepStatus::Succeeded) = (sr.published.as_deref(), sr.status) else {
            continue;
        };
        let rec = delonix_state::release::ReleaseRecord {
            namespace: run.namespace.clone(),
            release: release.to_string(),
            digest: digest.to_string(),
            image: step
                .publish
                .as_ref()
                .map(|p| substitute(&p.to, &run.commit))
                .unwrap_or_else(|| sr.image.clone()),
            commit: run.commit.clone(),
            pipeline: format!("{}/{}", run.namespace, run.pipeline),
            run_id: run.run_id.clone(),
            step: step.name.clone(),
            source_url: spec.source.url.clone(),
            source_ref: spec.source.git_ref.clone(),
            created_unix: run.finished_unix,
        };
        match delonix_state::release::ReleaseStore::open(root)?.append(&rec)? {
            None => done.push(format!("{release}@{digest}")),
            // Already released: the artefact is the same bytes, so the release
            // of it happened the first time and nothing was mutated. Saying
            // «proposed» here would claim a change this run did not make.
            Some(prev) => again.push(format!("{release}@{digest} (run {})", prev.run_id)),
        }
    }
    Ok(match (done.is_empty(), again.is_empty()) {
        (true, true) => super::po::tf(
            "nothing was proposed to {to}: no step carries 'release:', so this run released nothing",
            &[("to", &spec.propose.to)],
        ),
        (false, true) => super::po::tf(
            "proposed {releases} to {to} — the GitOpsSource applies it (ADR-0137 D1)",
            &[("releases", &done.join(", ")), ("to", &spec.propose.to)],
        ),
        (true, false) => super::po::tf(
            "already released: {releases} — nothing was proposed to {to}",
            &[("releases", &again.join(", ")), ("to", &spec.propose.to)],
        ),
        (false, false) => super::po::tf(
            "proposed {releases} to {to}; already released: {known}",
            &[
                ("releases", &done.join(", ")),
                ("to", &spec.propose.to),
                ("known", &again.join(", ")),
            ],
        ),
    })
}

/// Runs the graph in [`run_order`], returning each step's record and the run's
/// redacted log.
fn execute(
    root: &Path,
    namespace: &str,
    name: &str,
    spec: &PipelineSpec,
    run_id: &str,
    workspace: &Path,
    // The commit being built: what `${commit}` resolves to (F4b).
    commit: &str,
) -> Result<(Vec<StepRecord>, String)> {
    let (images, _) = super::util::open_stores()?;
    let secret_names: BTreeSet<&str> = spec
        .steps
        .iter()
        .flat_map(|s| s.secret_files.iter().map(String::as_str))
        .collect();
    let secrets = secret_values(root, &secret_names)?;
    let deadline = match spec.safety.as_ref().and_then(|s| s.timeout.as_deref()) {
        Some(t) => Some(
            Instant::now()
                + Duration::from_secs(super::gitops::parse_duration(t, "safety.timeout")?),
        ),
        None => None,
    };
    let size_limit = match spec.workspace.as_ref() {
        Some(w) => Some(
            super::compute_placement_eval::parse_quantity(&w.size, false)
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    Error::Invalid(super::po::tf(
                        "Pipeline '{name}': workspace.size '{size}' is not a size (e.g. 8Gi)",
                        &[("name", name), ("size", &w.size)],
                    ))
                })? as u64,
        ),
        None => None,
    };
    let workdir = step_workdir(&spec.source.path);

    let mut log = String::new();
    let mut records: Vec<StepRecord> = Vec::new();
    let mut ok: BTreeSet<String> = BTreeSet::new();
    // F4b: artefact name -> the digest the step that declared it produced. Only
    // a build fills it, and only on success, so a step that refers to an
    // artefact whose build failed is already skipped by `needs` before it could
    // read a stale entry.
    let mut produced: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for i in run_order(&spec.steps) {
        let step = &spec.steps[i];
        // A build names the image it will MAKE; a reference names one that
        // exists. Either way the record carries a name, so a run's history
        // reads the same for both kinds of step.
        //
        // A CONTAINER ACTION names its image in the `uses:` reference, and the
        // record keeps the reference WITHOUT the scheme: `docker://` says how
        // the author spelled it, and what ran is the image. Keeping the scheme
        // would put a string no `delonix image` command accepts in the history.
        let image = match (&step.uses, &step.image) {
            (Some(uses), _) => super::pipeline::container_action(uses)
                .unwrap_or(uses.as_str())
                .to_string(),
            (None, Some(i)) => match i.reference() {
                Some(r) => r.to_string(),
                None => i
                    .build()
                    .map(|b| substitute(&b.tag, commit))
                    .unwrap_or_default(),
            },
            (None, None) => String::new(),
        };
        // The record keeps what the AUTHOR wrote; what runs is the resolved
        // reference. A history that showed the id would have lost the one thing
        // a reader needs to match a step against the manifest.
        let resolved = resolve_produced(&image, &produced);
        let blocked: Vec<&str> = step
            .needs
            .iter()
            .filter(|n| !ok.contains(n.as_str()))
            .map(String::as_str)
            .collect();
        if !blocked.is_empty() {
            let why = super::po::tf(
                "skipped: it needs {steps}, which did not succeed",
                &[("steps", &blocked.join(", "))],
            );
            println!("  {}: {why}", step.name);
            records.push(StepRecord {
                name: step.name.clone(),
                image,
                image_id: None,
                published: None,
                status: StepStatus::Skipped,
                exit_code: None,
                duration_ms: 0,
                cache: CacheUse::None,
                reason: Some(why),
            });
            continue;
        }

        let started = Instant::now();
        if let Some(build) = step
            .image
            .as_ref()
            .and_then(super::pipeline::StepImage::build)
        {
            let (image_id, verdict) = build_step(workspace, build, commit);
            let duration_ms = started.elapsed().as_millis() as u64;
            let (status, reason, word) = match verdict {
                Ok(summary) => (StepStatus::Succeeded, None, summary),
                Err(why) => (StepStatus::Failed, Some(why.clone()), why),
            };
            println!("  {}: {word} ({} ms)", step.name, duration_ms);
            log.push_str(&format!(
                "== step {} (build {image}) ==\n{word}\n",
                step.name
            ));
            if status == StepStatus::Succeeded {
                ok.insert(step.name.clone());
                if let (Some(artefact), Some(id)) = (
                    step.produces
                        .as_deref()
                        .and_then(super::pipeline::produced_artefact),
                    image_id.as_deref(),
                ) {
                    produced.insert(artefact.to_string(), id.to_string());
                }
            }
            records.push(StepRecord {
                name: step.name.clone(),
                image: image.clone(),
                image_id,
                published: None,
                status,
                exit_code: None,
                duration_ms,
                cache: CacheUse::Miss,
                reason,
            });
            continue;
        }
        if let Some(publish) = &step.publish {
            let Published {
                image_id,
                digest: published,
                verdict,
            } = publish_step(
                &images,
                publish,
                commit,
                &resolve_produced(&publish.image, &produced),
            )?;
            let duration_ms = started.elapsed().as_millis() as u64;
            let (status, reason, word) = match verdict {
                Ok(summary) => (StepStatus::Succeeded, None, summary),
                Err(why) => (StepStatus::Failed, Some(why.clone()), why),
            };
            println!("  {}: {word} ({} ms)", step.name, duration_ms);
            log.push_str(&format!(
                "== step {} (publish {}) ==\n{word}\n",
                step.name, publish.image
            ));
            if status == StepStatus::Succeeded {
                ok.insert(step.name.clone());
            }
            records.push(StepRecord {
                name: step.name.clone(),
                image: publish.image.clone(),
                image_id,
                published,
                status,
                exit_code: None,
                duration_ms,
                cache: CacheUse::Miss,
                reason,
            });
            continue;
        }
        if let Some(admit) = &step.admit {
            let (image_id, verdict) =
                admit_step(&images, root, &resolve_produced(&admit.image, &produced))?;
            let duration_ms = started.elapsed().as_millis() as u64;
            let (status, reason, word) = match verdict {
                Ok(summary) => (StepStatus::Succeeded, None, summary),
                Err(why) => (StepStatus::Failed, Some(why.clone()), why),
            };
            println!("  {}: {word} ({} ms)", step.name, duration_ms);
            log.push_str(&format!(
                "== step {} (admit {}) ==\n{word}\n",
                step.name, admit.image
            ));
            if status == StepStatus::Succeeded {
                ok.insert(step.name.clone());
            }
            records.push(StepRecord {
                name: step.name.clone(),
                image: admit.image.clone(),
                image_id,
                published: None,
                status,
                exit_code: None,
                duration_ms,
                cache: CacheUse::Miss,
                reason,
            });
            continue;
        }
        if let Some(scan) = &step.scan {
            let (image_id, verdict) = scan_step(
                &images,
                root,
                scan,
                now_unix(),
                &resolve_produced(&scan.image, &produced),
            )?;
            let duration_ms = started.elapsed().as_millis() as u64;
            let (status, reason, word) = match verdict {
                Ok(summary) => (StepStatus::Succeeded, None, summary),
                Err(why) => (StepStatus::Failed, Some(why.clone()), why),
            };
            println!("  {}: {word} ({} ms)", step.name, duration_ms);
            log.push_str(&format!(
                "== step {} (scan {}) ==\n{word}\n",
                step.name, scan.image
            ));
            if status == StepStatus::Succeeded {
                ok.insert(step.name.clone());
            }
            records.push(StepRecord {
                name: step.name.clone(),
                image: scan.image.clone(),
                image_id,
                published: None,
                status,
                exit_code: None,
                duration_ms,
                cache: CacheUse::Miss,
                reason,
            });
            continue;
        }
        let image_id = match resolve_image(&images, &resolved) {
            Ok(id) => id,
            Err(e) if is_refusal(&e) => {
                let why = refused(&e);
                println!("  {}: {why}", step.name);
                log.push_str(&format!("== step {} (refused) ==\n{why}\n", step.name));
                records.push(StepRecord {
                    name: step.name.clone(),
                    image,
                    image_id: None,
                    published: None,
                    status: StepStatus::Failed,
                    exit_code: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    cache: CacheUse::None,
                    reason: Some(why),
                });
                continue;
            }
            Err(e) => return Err(e),
        };
        let ws_hash = super::build::hash_path_content(workspace, "", None)?;
        let key = step_key(
            &image_id,
            step.run.as_deref().unwrap_or_default(),
            &workdir,
            &step.secret_files,
            &step.with,
            &ws_hash,
        );

        let (status, exit_code, cache, reason, step_log) = if let Some(entry) = cached_entry(&key) {
            let cached_log = restore_entry(&entry, workspace)?;
            (
                StepStatus::Succeeded,
                Some(0),
                CacheUse::Hit,
                None,
                cached_log,
            )
        } else {
            let paths = cache_paths(name, step)?;
            let warm = warm_dir(root, namespace, name, &step.name);
            warm_restore(&warm, workspace, &paths);
            // The contract's three files, created EMPTY before the action
            // starts: an action appends to them, and `>> "$GITHUB_OUTPUT"` on a
            // path whose directory does not exist is a shell error the author
            // never wrote.
            if step.uses.is_some() {
                let dir = action_dir(workspace, &step.name);
                std::fs::create_dir_all(&dir)?;
                for (_, file) in ACTION_FILES {
                    std::fs::write(dir.join(file), b"")?;
                }
            }
            let doc = step_job(
                namespace, name, run_id, step, &resolved, &workdir, workspace,
            )?;
            match run_job(&doc, deadline) {
                Err(e) if is_refusal(&e) => (
                    StepStatus::Failed,
                    None,
                    CacheUse::Miss,
                    Some(refused(&e)),
                    String::new(),
                ),
                Err(e) => return Err(e),
                Ok((code, raw)) => {
                    // A container action's own account of what it did, BEFORE
                    // the workspace is measured or copied into the cache: the
                    // three files are read into the step's log and the whole
                    // `.delonix` directory removed, so a later step's workspace
                    // hash and the cache entry are the same as if the action
                    // had never run.
                    let (raw, masks) = match step.uses.is_some() {
                        false => (raw, Vec::new()),
                        true => action_result(workspace, &step.name, raw),
                    };
                    // `::add-mask::` joins the step's own secrets: a value the
                    // action asked to have hidden and that then appeared in the
                    // log would be a leak its author had explicitly tried to
                    // prevent.
                    let mut secrets = secrets.clone();
                    secrets.extend(masks);
                    let redacted = redact(&raw, &secrets);
                    let over = size_limit.filter(|limit| tree_bytes(workspace) > *limit);
                    match (code, over) {
                        (Some(0), None) => {
                            warm_save(&warm, workspace, &paths);
                            publish_entry(&key, workspace, &redacted);
                            (
                                StepStatus::Succeeded,
                                Some(0),
                                CacheUse::Miss,
                                None,
                                redacted,
                            )
                        }
                        (Some(0), Some(limit)) => (
                            StepStatus::Failed,
                            Some(0),
                            CacheUse::Miss,
                            Some(super::po::tf(
                                "the workspace grew past workspace.size ({limit} bytes)",
                                &[("limit", &limit.to_string())],
                            )),
                            redacted,
                        ),
                        (Some(n), _) => (
                            StepStatus::Failed,
                            Some(n),
                            CacheUse::Miss,
                            Some(super::po::tf("exited {code}", &[("code", &n.to_string())])),
                            redacted,
                        ),
                        (None, _) => (
                            StepStatus::Failed,
                            None,
                            CacheUse::Miss,
                            Some(
                                super::po::t("stopped at safety.timeout, before it exited").into(),
                            ),
                            redacted,
                        ),
                    }
                }
            }
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        let word = match (status, cache) {
            (StepStatus::Succeeded, CacheUse::Hit) => super::po::t("cache hit").to_string(),
            (StepStatus::Succeeded, _) => super::po::t("ran, exit 0").to_string(),
            _ => reason.clone().unwrap_or_default(),
        };
        println!("  {}: {word} ({} ms)", step.name, duration_ms);
        log.push_str(&format!(
            "== step {} ({}) ==\n",
            step.name,
            match cache {
                CacheUse::Hit => "cache hit",
                _ => "ran",
            }
        ));
        log.push_str(&step_log);
        if !step_log.ends_with('\n') && !step_log.is_empty() {
            log.push('\n');
        }
        if status == StepStatus::Succeeded {
            ok.insert(step.name.clone());
        }
        records.push(StepRecord {
            name: step.name.clone(),
            image,
            image_id: Some(image_id),
            published: None,
            status,
            exit_code,
            duration_ms,
            cache,
            reason,
        });
    }
    Ok((records, log))
}

/// Writes `<run-id>.json` and `<run-id>.log` (D7): one file per run, never
/// rewritten.
fn write_run(root: &Path, rec: &RunRecord, log: &str) -> Result<()> {
    let dir = runs_dir(root, &rec.namespace, &rec.pipeline);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{}.log", rec.run_id)), log)?;
    std::fs::write(
        dir.join(format!("{}.json", rec.run_id)),
        serde_json::to_vec_pretty(rec)?,
    )?;
    Ok(())
}

/// Every recorded run of a pipeline, oldest first.
pub(crate) fn list_runs(runs: &Path) -> Vec<RunRecord> {
    let Ok(entries) = std::fs::read_dir(runs) else {
        return Vec::new();
    };
    let mut out: Vec<RunRecord> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|raw| serde_json::from_slice(&raw).ok())
        .collect();
    out.sort_by(|a, b| {
        (a.started_unix, a.run_id.as_str()).cmp(&(b.started_unix, b.run_id.as_str()))
    });
    out
}

/// The last run of a pipeline, when it has one.
pub(crate) fn last_run(namespace: &str, name: &str) -> Option<RunRecord> {
    list_runs(&runs_dir(&state_root(), namespace, name)).pop()
}

/// D7: keeps the newest `keep` runs and removes the rest — the record and its
/// log together, because a run whose log is gone is half a record.
pub(crate) fn trim_runs(runs: &Path, keep: u32) {
    let all = list_runs(runs);
    let excess = all.len().saturating_sub(keep as usize);
    for r in all.into_iter().take(excess) {
        let _ = std::fs::remove_file(runs.join(format!("{}.json", r.run_id)));
        let _ = std::fs::remove_file(runs.join(format!("{}.log", r.run_id)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(yaml: &str) -> Vec<StepSpec> {
        serde_yaml::from_str(yaml).unwrap()
    }

    const DIGEST: &str = "sha256:ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12";

    /// A spec with one publish step carrying `release:`, and a run record in
    /// which that step published `DIGEST`.
    fn released_run(status: StepStatus, published: Option<&str>) -> (PipelineSpec, RunRecord) {
        let spec: PipelineSpec = serde_yaml::from_str(
            "mode: native\nsource: { url: 'file:///srv/r', ref: refs/heads/main }\nsteps: [{ name: publish, publish: { image: 'web:1', to: 'reg.io/apps/web:${commit}' }, release: web }]\npropose: { to: GitOpsSource/production }\n",
        )
        .unwrap();
        let run = RunRecord {
            run_id: "run-1".into(),
            namespace: "production".into(),
            pipeline: "web".into(),
            commit: "abc1234".into(),
            started_unix: 1_765_900_000,
            finished_unix: 1_765_900_060,
            result: "succeeded".into(),
            steps: vec![StepRecord {
                name: "publish".into(),
                image: "web:1".into(),
                image_id: Some("sha256:local".into()),
                published: published.map(str::to_string),
                status,
                exit_code: None,
                duration_ms: 10,
                cache: CacheUse::Miss,
                reason: None,
            }],
        };
        (spec, run)
    }

    /// D4 guard 1: a successful publish writes an append-only record named by
    /// the digest, and a second run of the same artefact changes nothing.
    #[test]
    fn a_published_digest_becomes_an_append_only_release_record() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (spec, run) = released_run(StepStatus::Succeeded, Some(DIGEST));

        let said = record_releases(root, &spec, &run).unwrap();
        assert!(said.contains("proposed"), "{said}");
        assert!(said.contains(DIGEST), "names the digest: {said}");
        assert!(
            said.contains("GitOpsSource/production"),
            "names who applies it: {said}"
        );

        let store = delonix_state::release::ReleaseStore::open(root).unwrap();
        let rec = store.load("production", "web", DIGEST).unwrap();
        // The provenance a node can answer «what is live, and from which
        // commit» with, without reaching the forge.
        assert_eq!(rec.commit, "abc1234");
        assert_eq!(rec.pipeline, "production/web");
        assert_eq!(rec.run_id, "run-1");
        assert_eq!(rec.source_ref, "refs/heads/main");
        // `to` carries `${commit}`, and the record keeps the reference as it
        // was PUBLISHED, not as it was written.
        assert_eq!(rec.image, "reg.io/apps/web:abc1234");

        // The same artefact again: already released, nothing mutated.
        let (spec2, mut run2) = released_run(StepStatus::Succeeded, Some(DIGEST));
        run2.run_id = "run-2".into();
        let said = record_releases(root, &spec2, &run2).unwrap();
        assert!(said.contains("already released"), "{said}");
        assert!(said.contains("run-1"), "says which run released it: {said}");
        assert_eq!(
            store.load("production", "web", DIGEST).unwrap().run_id,
            "run-1",
            "nothing was mutated in place"
        );
        assert_eq!(store.list("production", "web").len(), 1);
    }

    /// Nothing is recorded without a digest to name the record with: a failed
    /// publish, or a step that reported none.
    #[test]
    fn nothing_is_released_without_a_digest() {
        for (status, published) in [
            (StepStatus::Failed, Some(DIGEST)),
            (StepStatus::Succeeded, None),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (spec, run) = released_run(status, published);
            let said = record_releases(tmp.path(), &spec, &run).unwrap();
            assert!(
                said.contains("nothing was proposed"),
                "for {status:?}/{published:?}: {said}"
            );
            assert!(
                delonix_state::release::ReleaseStore::open(tmp.path())
                    .unwrap()
                    .list("production", "web")
                    .is_empty(),
                "no record was written"
            );
        }
    }

    /// Writes the status a GitOpsSource pass would have written.
    fn pass_status(root: &Path, source: &str, result: &str, changed: Option<bool>, at_unix: u64) {
        let dir = root.join("gitops").join("production").join(source);
        std::fs::create_dir_all(&dir).unwrap();
        let st = super::super::gitops::PassStatus {
            result: result.into(),
            commit: Some("deadbeef".into()),
            applied: Some("deadbeef".into()),
            changed,
            attested: None,
            at_unix,
            message: "whatever the pass said".into(),
        };
        std::fs::write(dir.join("status.json"), serde_json::to_vec(&st).unwrap()).unwrap();
    }

    /// F5: green ONLY when the plan is empty, and the three outcomes are three
    /// different answers — «landed», «refused» and «we cannot tell» never read
    /// the same.
    #[test]
    fn observe_is_green_only_on_a_pass_that_changed_nothing() {
        // Nothing recorded at all.
        let tmp = tempfile::tempdir().unwrap();
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
            .expect_err("no pass is not a pass")
            .to_string();
        assert!(e.contains("did not reach an empty plan"), "{e}");
        assert!(e.contains("no pass recorded"), "says what it saw: {e}");

        // A pass that applied a change: the plan was NOT empty.
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", Some(true), 200);
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
            .expect_err("it applied something, so the plan was not empty")
            .to_string();
        assert!(e.contains("it applied a change"), "{e}");

        // A pass that changed nothing: green.
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", Some(false), 200);
        observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
            .expect("an empty plan after the run started is the green state");

        // The same pass, but BEFORE the run began: it cannot be the pass that
        // applied what this run proposed.
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", Some(false), 50);
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
            .expect_err("a pass older than the run proves nothing about it")
            .to_string();
        assert!(e.contains("did not reach an empty plan"), "{e}");

        // A refused pass is the run's failure, carrying the pass's own
        // sentence, which already names the resource.
        for result in ["rejected", "blocked", "failed"] {
            let tmp = tempfile::tempdir().unwrap();
            pass_status(tmp.path(), "production", result, None, 200);
            let e = observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
                .expect_err("a refused pass fails the run")
                .to_string();
            assert!(e.contains(result), "names the result: {e}");
            assert!(e.contains("whatever the pass said"), "carries the why: {e}");
        }
    }

    /// ADR-0143's soak: the plan must stay empty CONTINUOUSLY. With a soak
    /// longer than the window, a plan that is empty the whole time still does
    /// not go green — and the message says so rather than claiming the plan was
    /// never empty, which is the lie this test exists to catch.
    #[test]
    fn a_soak_that_has_not_elapsed_is_not_green_and_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", Some(false), 200);
        // soak 100s inside a 0s window: the observation qualifies immediately
        // and the soak cannot possibly have elapsed.
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 100, 100)
            .expect_err("the soak has not elapsed")
            .to_string();
        // It says BOTH halves of the truth: the plan did go empty, and the
        // soak is what was not met. The older single sentence began «did not
        // reach an empty plan», which sent the reader to look at a plan that
        // was fine.
        assert!(e.contains("reached an empty plan"), "{e}");
        assert!(e.contains("did not hold it for 100s"), "{e}");
        assert!(
            e.contains("restarted 0 time(s)"),
            "nothing interrupted it: {e}"
        );
        assert!(
            !e.contains("did not reach an empty plan"),
            "it must not blame the plan: {e}"
        );

        // A soak of zero is the behaviour before the field: green at once.
        observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
            .expect("soak 0 is the old behaviour, byte for byte");
    }

    /// The soak is named ONLY when it is the obstacle. Found by running a real
    /// pipeline: a source with no pass since the run began was told «plan
    /// empty, soak 20s not met (empty for 0s at the end)» — three claims, of
    /// which the only true one was that nothing qualified.
    #[test]
    fn the_soak_is_named_only_when_it_is_the_obstacle() {
        // No soak at all: no sentence about one.
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", Some(true), 200);
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
            .expect_err("it applied a change")
            .to_string();
        assert!(!e.contains("soak"), "no soak, no sentence about one: {e}");

        // A soak IS set, and a pass exists — but it predates the run, so
        // nothing ever qualified. The soak was never the obstacle.
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", Some(false), 50);
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 20, 100)
            .expect_err("a pass older than the run proves nothing")
            .to_string();
        assert!(e.contains("did not reach an empty plan"), "{e}");
        assert!(
            !e.contains("soak"),
            "nothing qualified, so the soak is not what failed: {e}"
        );

        // A soak set, and a pass that DID qualify: now it is the obstacle, and
        // the other sentence says so.
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", Some(false), 200);
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 20, 100)
            .expect_err("the soak has not elapsed")
            .to_string();
        assert!(e.contains("did not hold it for 20s"), "{e}");
    }

    /// `changed: None` is a status written before the field existed. It says
    /// NOTHING about that pass's plan, and must never read as «empty».
    #[test]
    fn a_pass_without_the_field_is_unknown_and_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        pass_status(tmp.path(), "production", "synced", None, 200);
        let e = observe_until(tmp.path(), "production", "web", "production", 0, 0, 100)
            .expect_err("silence is not an empty plan")
            .to_string();
        assert!(e.contains("predates the field"), "{e}");
        assert!(
            !e.contains("plan empty"),
            "never claims the plan was empty: {e}"
        );
    }

    /// A run with no `release:` anywhere says so, instead of the older line
    /// that promised the record «arrives with phase F4».
    #[test]
    fn a_run_without_a_release_says_it_released_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let spec: PipelineSpec = serde_yaml::from_str(
            "mode: native\nsource: { url: 'file:///srv/r', ref: refs/heads/main }\nsteps: [{ name: test, image: alpine:3, run: echo ok }]\npropose: { to: GitOpsSource/production }\n",
        )
        .unwrap();
        let (_, mut run) = released_run(StepStatus::Succeeded, Some(DIGEST));
        run.steps[0].name = "test".into();
        let said = record_releases(tmp.path(), &spec, &run).unwrap();
        assert!(said.contains("no step carries 'release:'"), "{said}");
    }

    /// `needs` decides the order, and the document order breaks ties — a
    /// step written first but needing a later one runs after it.
    #[test]
    fn the_order_follows_needs_and_keeps_the_document_order_otherwise() {
        let s = steps(
            "[{ name: publish, needs: [build] }, { name: test }, { name: build, needs: [test] }, { name: lint }]",
        );
        let names: Vec<&str> = run_order(&s)
            .into_iter()
            .map(|i| s[i].name.as_str())
            .collect();
        assert_eq!(names, ["test", "build", "publish", "lint"]);
    }

    fn no_with() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// Every input that changes a step's result changes its key, and the
    /// order in which secrets are named does not.
    #[test]
    fn the_key_moves_with_each_input_and_not_with_the_order_of_secrets() {
        let base = step_key(
            "img1",
            "make",
            "/workspace",
            &["a".into(), "b".into()],
            &no_with(),
            "ws1",
        );
        assert_eq!(
            base,
            step_key(
                "img1",
                "make",
                "/workspace",
                &["b".into(), "a".into()],
                &no_with(),
                "ws1"
            ),
            "the order of secretFiles is not an input"
        );
        for other in [
            step_key(
                "img2",
                "make",
                "/workspace",
                &["a".into(), "b".into()],
                &no_with(),
                "ws1",
            ),
            step_key(
                "img1",
                "make test",
                "/workspace",
                &["a".into(), "b".into()],
                &no_with(),
                "ws1",
            ),
            step_key(
                "img1",
                "make",
                "/workspace/app",
                &["a".into(), "b".into()],
                &no_with(),
                "ws1",
            ),
            step_key(
                "img1",
                "make",
                "/workspace",
                &["a".into()],
                &no_with(),
                "ws1",
            ),
            step_key(
                "img1",
                "make",
                "/workspace",
                &["a".into(), "b".into()],
                &no_with(),
                "ws2",
            ),
        ] {
            assert_ne!(base, other);
        }
    }

    /// The key never matches a build key: the format is linked first.
    #[test]
    fn the_key_starts_from_the_pipeline_format_not_the_builds() {
        use super::super::build::{hash_link, layers};
        let k = step_key("i", "r", "/workspace", &[], &no_with(), "w");
        let from_build = hash_link(&hash_link("", layers::CACHE_FORMAT), "IMAGE:i");
        assert_ne!(
            hash_link("", CACHE_FORMAT),
            hash_link("", layers::CACHE_FORMAT)
        );
        assert!(!k.is_empty() && k != from_build);
    }

    /// A secret value never reaches the stored log, whole or one PEM line at a
    /// time, and the longer of two overlapping values is replaced whole.
    #[test]
    fn redaction_removes_whole_values_and_long_lines_of_multi_line_ones() {
        let pem = "-----BEGIN KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END KEY-----\n"
            .to_string();
        let log =
            "token=s3cr3t-token-long\npart s3cr3t\nkey line MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n";
        let out = redact(log, &["s3cr3t".into(), "s3cr3t-token-long".into(), pem]);
        assert!(!out.contains("s3cr3t"), "{out}");
        assert!(!out.contains("MIIEvQ"), "{out}");
        assert!(
            out.contains("token=***\n"),
            "the longer value went whole: {out}"
        );
    }

    /// A short line of a multi-line secret is not searched on its own (it
    /// would blank the log), but the whole value still is.
    #[test]
    fn a_short_line_of_a_multi_line_secret_is_not_a_needle_of_its_own() {
        let out = redact("ok\nab\n", &["ab\ncd-long-line-here".into()]);
        assert_eq!(out, "ok\nab\n");
    }

    /// The Job a step lowers to: named by D7, `Never` restarted, the workspace
    /// mounted, the secrets as FILES (D5), and the labels a later run sweeps by.
    #[test]
    fn a_step_lowers_to_a_job_named_by_d7_with_its_secrets_as_files() {
        let s = &steps(
            "[{ name: test, image: 'alpine:3.20', run: 'echo ok', secretFiles: [ci-token] }]",
        )[0];
        let doc = step_job(
            "prod",
            "web",
            "ab12cd34",
            s,
            "alpine:3.20",
            "/workspace",
            Path::new("/w"),
        )
        .unwrap();
        assert_eq!(doc.kind, k::JOB);
        assert_eq!(doc.metadata.name, "web-ab12cd34-test");
        assert_eq!(doc.metadata.labels.get(PIPELINE_LABEL).unwrap(), "prod.web");
        assert_eq!(doc.metadata.labels.get(RUN_LABEL).unwrap(), "ab12cd34");
        let spec = &doc.spec;
        assert_eq!(spec["restartPolicy"].as_str(), Some("Never"));
        assert_eq!(spec["secretFiles"].as_bool(), Some(true));
        let c = &spec["containers"][0];
        assert_eq!(c["command"][2].as_str(), Some("echo ok"));
        assert_eq!(c["workingDir"].as_str(), Some("/workspace"));
        assert_eq!(
            c["envFrom"][0]["secretRef"]["name"].as_str(),
            Some("ci-token")
        );
        assert!(c.get("env").is_none(), "no secret as a variable");
        assert_eq!(spec["volumes"][0]["hostPath"]["path"].as_str(), Some("/w"));
        // It lowers through the Job's own path, keeping `Never`.
        let pod = super::super::job::lower_job(&doc).unwrap();
        assert_eq!(pod.kind, k::POD);
        assert_eq!(pod.spec["restartPolicy"].as_str(), Some("Never"));
    }

    /// A container action is an image that already IS the command. `command` on
    /// a Pod container overrides the image ENTRYPOINT, so setting it here would
    /// have run an empty shell and exited 0 — a green step that did nothing.
    #[test]
    fn a_container_action_runs_its_own_entrypoint_with_the_contract() {
        let s = &steps(
            "[{ name: lint, uses: 'docker://ghcr.io/org/linter@sha256:ab', with: { path: ., 'my-input': x, 'two words': y } }]",
        )[0];
        let doc = step_job(
            "prod",
            "web",
            "ab12cd34",
            s,
            "ghcr.io/org/linter@sha256:ab",
            "/workspace",
            Path::new("/w"),
        )
        .unwrap();
        let c = &doc.spec["containers"][0];
        assert!(
            c.get("command").is_none(),
            "the action's own entrypoint runs: {c:?}"
        );
        let env: std::collections::BTreeMap<&str, &str> = c["env"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap(), e["value"].as_str().unwrap()))
            .collect();
        assert_eq!(env["GITHUB_WORKSPACE"], "/workspace");
        assert_eq!(
            env["GITHUB_OUTPUT"],
            "/workspace/.delonix/action/lint/output"
        );
        assert_eq!(env["GITHUB_ENV"], "/workspace/.delonix/action/lint/env");
        assert_eq!(
            env["GITHUB_STEP_SUMMARY"],
            "/workspace/.delonix/action/lint/summary"
        );
        assert_eq!(env["INPUT_PATH"], ".");
        assert_eq!(env["INPUT_MY-INPUT"], "x", "the toolkit keeps the hyphen");
        assert_eq!(env["INPUT_TWO_WORDS"], "y", "and turns a space into one");
        // Nothing invented beside the contract: a variable this engine cannot
        // answer honestly is ABSENT, so an action reads «not set» rather than
        // «set to nothing».
        for absent in ["GITHUB_TOKEN", "GITHUB_SHA", "GITHUB_REPOSITORY"] {
            assert!(!env.contains_key(absent), "{absent} must not be invented");
        }
    }

    /// Only the commands this engine can act on, and the rest left in the log
    /// as the action wrote them.
    #[test]
    fn only_the_workflow_commands_this_engine_can_honour_are_read() {
        let log = concat!(
            "::add-mask::s3cr3t\n",
            "::error file=src/a.rs,line=12::build broke\n",
            "::warning::deprecated\n",
            "::notice::done\n",
            "::set-output name=sha::abc\n",
            "::group::details\n",
            "plain output\n",
        );
        assert_eq!(
            workflow_commands(log),
            vec![
                Command::Mask("s3cr3t".into()),
                // The annotation's file/line parameters have nowhere to go in
                // this engine, so the MESSAGE is kept and they are not invented
                // into something they are not.
                Command::Annotation("error".into(), "build broke".into()),
                Command::Annotation("warning".into(), "deprecated".into()),
                Command::Annotation("notice".into(), "done".into()),
            ],
            "set-output and group are not honoured, and plain output is not a command"
        );
    }

    /// A container action has no `run:`, so without `with:` in the key two
    /// steps running the SAME action image over the same workspace key
    /// identically — and the second would be a cache hit replaying the first
    /// one's result under different inputs.
    #[test]
    fn two_actions_with_different_inputs_do_not_share_a_cache_entry() {
        let one = BTreeMap::from([("path".to_string(), "src".to_string())]);
        let two = BTreeMap::from([("path".to_string(), "docs".to_string())]);
        assert_ne!(
            step_key("img", "", "/workspace", &[], &one, "ws"),
            step_key("img", "", "/workspace", &[], &two, "ws"),
        );
        // And the order an author wrote them in is not an input.
        let a = BTreeMap::from([("a".to_string(), "1".to_string()), ("b".into(), "2".into())]);
        let b = BTreeMap::from([("b".to_string(), "2".to_string()), ("a".into(), "1".into())]);
        assert_eq!(
            step_key("img", "", "/workspace", &[], &a, "ws"),
            step_key("img", "", "/workspace", &[], &b, "ws"),
        );
    }

    /// `source.path` moves where a step starts; `.` is the root.
    #[test]
    fn the_working_directory_follows_source_path() {
        assert_eq!(step_workdir(""), "/workspace");
        assert_eq!(step_workdir("."), "/workspace");
        assert_eq!(step_workdir("/app/"), "/workspace/app");
        assert_eq!(step_workdir("./svc/api"), "/workspace/svc/api");
    }

    /// A `cache:` path that could leave the workspace is refused by name.
    #[test]
    fn a_cache_path_outside_the_workspace_is_refused() {
        for bad in ["../x", "/abs", "a/../b", "./x", ""] {
            let s = &steps(&format!("[{{ name: t, run: x, cache: ['{bad}'] }}]"))[0];
            assert!(cache_paths("p", s).is_err(), "{bad:?} was accepted");
        }
        let s = &steps("[{ name: t, run: x, cache: ['target/', 'node_modules'] }]")[0];
        assert_eq!(cache_paths("p", s).unwrap(), ["target", "node_modules"]);
    }

    /// D7: retention keeps the newest runs and takes each removed run's log
    /// with it.
    #[test]
    fn retention_keeps_the_newest_runs_and_removes_each_log_with_its_record() {
        let dir = tempfile::tempdir().unwrap();
        for (i, id) in ["r1", "r2", "r3"].iter().enumerate() {
            let rec = RunRecord {
                run_id: id.to_string(),
                namespace: "ns".into(),
                pipeline: "p".into(),
                commit: "c".into(),
                started_unix: 100 + i as u64,
                finished_unix: 100 + i as u64,
                result: "succeeded".into(),
                steps: Vec::new(),
            };
            std::fs::write(
                dir.path().join(format!("{id}.json")),
                serde_json::to_vec(&rec).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.path().join(format!("{id}.log")), "x").unwrap();
        }
        trim_runs(dir.path(), 2);
        let left: Vec<String> = list_runs(dir.path())
            .into_iter()
            .map(|r| r.run_id)
            .collect();
        assert_eq!(left, ["r2", "r3"]);
        assert!(
            !dir.path().join("r1.log").exists(),
            "the log went with its run"
        );
        assert!(dir.path().join("r3.log").exists());
    }

    /// F3: the timer's pass runs a commit once. The same commit after a FAILED
    /// run is not retried either — the result is reported, and `pipeline run`
    /// without the flag is how a person runs it again.
    #[test]
    fn the_timer_runs_a_commit_once_and_does_not_retry_a_failure() {
        let rec = |commit: &str, result: &str| RunRecord {
            run_id: "r1".into(),
            namespace: "ns".into(),
            pipeline: "p".into(),
            commit: commit.into(),
            started_unix: 1,
            finished_unix: 2,
            result: result.into(),
            steps: Vec::new(),
        };
        assert_eq!(moved(None, "aaa"), Moved::Run, "never run: run");
        assert_eq!(
            moved(Some(&rec("aaa", "succeeded")), "bbb"),
            Moved::Run,
            "the ref moved: run"
        );
        assert_eq!(
            moved(Some(&rec("aaa", "succeeded")), "aaa"),
            Moved::AlreadyRun {
                run_id: "r1".into(),
                result: "succeeded".into()
            }
        );
        assert_eq!(
            moved(Some(&rec("aaa", "failed")), "aaa"),
            Moved::AlreadyRun {
                run_id: "r1".into(),
                result: "failed".into()
            },
            "a failed commit is reported, not retried every interval"
        );
    }

    /// D6: every way the database could not have found a finding fails the
    /// step, and only a database that could have found one may say «none».
    #[test]
    fn a_scan_that_could_not_have_found_anything_fails_instead_of_passing() {
        use delonix_scanner::admission::Gap;
        use delonix_scanner::Severity;
        let day = 86_400;
        let now = 1_000 * day;
        let fresh = |findings, worst| ScanFacts {
            placeholder: false,
            no_inventory: false,
            gap: None,
            synced_unix: Some(now - 2 * day),
            now_unix: now,
            findings,
            worst,
            fail_on: Severity::High,
            feed: "https://feed.invalid/Alpine/all.zip",
        };
        assert!(judge(&fresh(0, None)).is_ok(), "a fresh feed, no findings");
        assert!(
            judge(&fresh(3, Some(Severity::Medium))).is_ok(),
            "findings below failOn pass"
        );
        let worst = judge(&fresh(2, Some(Severity::High))).unwrap_err();
        assert!(worst.contains("high"), "names the worst: {worst}");
        assert!(
            judge(&fresh(1, Some(Severity::Critical))).is_err(),
            "above failOn"
        );

        // Each of these found NOTHING — and each must fail, not pass.
        let gap = Gap::NoAdvisories {
            release: "alpine:3.20".into(),
        };
        let cases: Vec<(&str, ScanFacts)> = vec![
            (
                "the embedded placeholder",
                ScanFacts {
                    placeholder: true,
                    ..fresh(0, None)
                },
            ),
            (
                "an image with no inventory",
                ScanFacts {
                    no_inventory: true,
                    ..fresh(0, None)
                },
            ),
            (
                "a feed with nothing for the release",
                ScanFacts {
                    gap: Some(&gap),
                    ..fresh(0, None)
                },
            ),
            (
                "a feed synced 30 days ago",
                ScanFacts {
                    synced_unix: Some(now - 30 * day),
                    ..fresh(0, None)
                },
            ),
            (
                "a database with no sync time",
                ScanFacts {
                    synced_unix: None,
                    ..fresh(0, None)
                },
            ),
        ];
        for (what, facts) in cases {
            let why = judge(&facts).expect_err(what);
            assert!(why.contains("ADR-0137 D6"), "{what}: {why}");
        }
        // The threshold is the report's: 14 days passes, 15 does not.
        let at = |age| ScanFacts {
            synced_unix: Some(now - age * day),
            ..fresh(0, None)
        };
        assert!(judge(&at(super::super::scan::FEED_STALE_AFTER_DAYS)).is_ok());
        let stale = judge(&at(super::super::scan::FEED_STALE_AFTER_DAYS + 1)).unwrap_err();
        assert!(stale.contains("15 days ago"), "names the age: {stale}");
    }

    /// A refusal is the commit's result and is recorded; a failure of the
    /// moment is not, so the next fire retries it.
    #[test]
    fn a_refusal_is_recorded_and_a_failure_of_the_moment_is_not() {
        let policy = Error::coded(
            7802,
            Error::PermissionDenied("refused by this node's runtime policy".into()),
        );
        assert!(is_refusal(&policy), "the RuntimePolicy (DX-7802)");
        assert!(
            is_refusal(&Error::Invalid(
                "image REJECTED by the admission policy".into()
            )),
            "the pull's admission"
        );
        assert!(
            refused(&policy).contains("runtime policy"),
            "names the rule"
        );
        for transient in [
            Error::Registry("connection reset".into()),
            Error::Unavailable("registry down".into()),
            Error::Timeout("pull".into()),
            Error::Io(std::io::Error::other("disk full")),
            Error::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        ] {
            assert!(
                !is_refusal(&transient),
                "{transient} is retried, not recorded"
            );
        }
    }
}
