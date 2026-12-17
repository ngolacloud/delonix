//! `kind: Pipeline` — ADR-0137. **F1** is the Kind (this module): the facts
//! row, the record, the validation and the generic verbs. **F2** is the
//! executor, `delonix pipeline run`, in [`super::pipeline_run`]. **F3** is the
//! trigger: applying a Pipeline arms a `delonix-pipeline-<ns>.<name>.timer`
//! (the GitOpsSource's timer, shared through [`super::gitops::TimerOwner`])
//! whose fire runs ONE pass and exits — and runs nothing at apply time.
//!
//! `delonix get pipelines`, `describe pipeline <name>` and `delete pipeline
//! <name>` route into the helpers at the bottom of this module. The imperative
//! leaves are `run`, `status`, `suspend` and `resume`; `import` is F7.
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
use std::path::{Path, PathBuf};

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
    /// `github` or `gitlab` — and nothing else; see `FORGE_KIND_CHOICES`.
    #[schemars(extend("enum" = ["github", "gitlab"]))]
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
/// `admit`, `publish`, `release` and `uses` — arrive with F4b and F7, and a
/// binary that silently ignored one would run a pipeline whose author believed
/// it was admitting. Refused by name, like everything else here. `scan` is
/// here since F4a.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepSpec {
    pub(crate) name: String,
    /// The image the step runs: a REFERENCE, or a `build:` block that makes
    /// one. D8: a digest in `attached`, a tag tolerated in `native` — a rule
    /// about references, so it does not reach a build, which produces the
    /// digest rather than naming it.
    #[serde(default)]
    pub(crate) image: Option<StepImage>,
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
    /// F4a (D6): a step that judges an image against this node's advisories
    /// instead of running a command. It runs nothing, so it takes none of
    /// `image`, `run`, `cache` or `secretFiles`.
    #[serde(default)]
    pub(crate) scan: Option<ScanStep>,
    /// F4b: «the REAL admission, before any apply». Judges an image against
    /// this node's runtime policy, through the same `gate::decide` the node
    /// API and the CRI share — so a pipeline cannot be told «admitted» by one
    /// code path and «refused» by another at apply. Runs nothing, like `scan`.
    #[serde(default)]
    pub(crate) admit: Option<AdmitStep>,
    /// F4b: `publish by digest` — the step that puts an image in a registry and
    /// reports the **manifest digest** the registry stored it under. Runs
    /// nothing, like `scan` and `admit`.
    #[serde(default)]
    pub(crate) publish: Option<PublishStep>,
    /// F4b (D4): the release this step's published digest is recorded under —
    /// the append-only record a run PROPOSES, in place of a commit back to the
    /// configuration repository.
    ///
    /// Only beside `publish:`. A `release:` on any other step is refused by
    /// name: nothing there produced a digest, and a release record is named by
    /// digest, so the step is one whose author expected something to be
    /// recorded that cannot be.
    #[serde(default)]
    pub(crate) release: Option<String>,
    /// F4b: the artefact this step produced, as `<name>@${digest}` — the ADR's
    /// own spelling.
    ///
    /// A later step refers to it by writing the SAME token, and the engine
    /// resolves the whole thing to what the build actually produced. It is a
    /// reference to an artefact, not a string template: `${digest}` is never
    /// substituted into text, because `<name>@<the digest>` is not a reference
    /// this node's image store can resolve — only the digest is.
    ///
    /// Only beside `image: { build: … }`. A step that does not build produced
    /// no digest, so there is nothing for the name to stand for.
    #[serde(default)]
    pub(crate) produces: Option<String>,
    /// F7: a CONTAINER ACTION, `uses: docker://<reference>`.
    ///
    /// This is a step type, not a workflow engine. The ADR says so in as many
    /// words — «no compatibility with Actions is promised» — and the scheme is
    /// what draws the line: `docker://` names an OCI image, which this engine
    /// already runs, while `actions/checkout@v4` names a JavaScript action that
    /// needs a node runtime in the image and the marketplace egress a confined
    /// site does not have. Anything that is not `docker://` is REFUSED BY NAME
    /// rather than resolved, because the refusal list is the honest product:
    /// it tells someone in ten seconds whether their workflow fits.
    ///
    /// The reference is an ordinary step image once the scheme is off, so D8
    /// reaches it: a digest in `attached`, a tag tolerated in `native`.
    #[serde(default)]
    pub(crate) uses: Option<String>,
    /// F7: the container action's inputs, each reaching the step as
    /// `INPUT_<NAME>`.
    ///
    /// Only beside `uses:`. A `with:` on any other step would be an author
    /// expecting inputs to reach something that reads none.
    #[serde(default)]
    pub(crate) with: BTreeMap<String, String>,
}

/// The scheme that makes a `uses:` a container action.
pub(crate) const USES_SCHEME: &str = "docker://";

/// The image reference inside `uses: docker://<reference>`, or `None` when the
/// text is not that shape. PURE.
pub(crate) fn container_action(uses: &str) -> Option<&str> {
    let reference = uses.strip_prefix(USES_SCHEME)?;
    (!reference.is_empty()).then_some(reference)
}

/// The variable a container action reads one input from. PURE.
///
/// `@actions/core`'s `getInput` computes `INPUT_${name.replace(/ /g, '_')
/// .toUpperCase()}`, so a SPACE becomes an underscore and a HYPHEN does not:
/// `with: { my-input: x }` has to arrive as `INPUT_MY-INPUT`, which is not a
/// name a shell can export. Matching the toolkit is the point — an action
/// calling `getInput('my-input')` finds nothing under `INPUT_MY_INPUT`, and a
/// step whose input silently did not arrive is the accepted-then-ignored shape
/// this engine keeps removing. The variable reaches the container through the
/// Pod's `env`, which carries a name and a value and asks nothing of the shell.
pub(crate) fn input_var(name: &str) -> String {
    format!("INPUT_{}", name.replace(' ', "_").to_uppercase())
}

/// The suffix that makes a token a reference to a produced artefact.
pub(crate) const PRODUCES_SUFFIX: &str = "@${digest}";

/// The artefact name in `<name>@${digest}`, or `None` when the text is not that
/// shape. PURE.
///
/// The WHOLE text has to be the token: `web@${digest}` is a reference,
/// `registry/web@${digest}:1` is an author writing something else. Leading or
/// trailing space is not trimmed away either — a reference with a space in it
/// would not resolve, and silently accepting it would hide the typo.
pub(crate) fn produced_artefact(text: &str) -> Option<&str> {
    let name = text.strip_suffix(PRODUCES_SUFFIX)?;
    (!name.is_empty()).then_some(name)
}

/// Whether an artefact name is one a step may declare. PURE.
///
/// The charset a registry repository accepts, and lowercase only, because the
/// name is what an author will later push under: a name that cannot become a
/// repository is a name that cannot leave the node, and refusing it here is
/// cheaper than refusing it at `publish`.
pub(crate) fn valid_artefact_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | '/')
        })
        && !name.starts_with(['-', '.', '/'])
        && !name.ends_with(['-', '.', '/'])
        && !name.contains("//")
}

/// `scan: { image, failOn }` (ADR-0137 D6).
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScanStep {
    /// The image to judge, pulled the way a step's image is when it is not
    /// here yet.
    pub(crate) image: String,
    /// The lowest severity that fails the run: `low`, `medium`, `high` or
    /// `critical`. `high` when not written (D6).
    #[serde(default = "scan_fail_on_high", rename = "failOn")]
    pub(crate) fail_on: String,
}

fn scan_fail_on_high() -> String {
    "high".into()
}

/// A step's `image:` — one of two shapes, which is why it is an enum and not
/// two fields.
///
/// The ADR writes the build NESTED under `image:`
/// (`image: { build: { tag, file } }`) rather than as a sibling `build:`, and
/// that is the shape built here: a step has one image, obtained one of two
/// ways, and two sibling fields would have made «both at once» expressible and
/// then needed a refusal for it.
///
/// `untagged` is kept for SERIALIZING and for the published schema (which
/// becomes an `anyOf`, the honest description of a field with two shapes), and
/// `Deserialize` is written by hand instead of derived.
///
/// The reason is a message, and it was found by the test below rather than
/// reasoned about: with a derived untagged enum, `build: { tag: 'x', fil: D }`
/// is refused with **«data did not match any variant of untagged enum
/// StepImage»**. serde tries each variant, discards each variant's error, and
/// reports only that nothing matched. An author who typed `fil` is told about
/// an enum they never wrote and never learns which key is wrong.
///
/// Deciding on the YAML shape first — a string is a reference, anything else
/// is the build block — means the build block's own error is the one that
/// reaches the author, naming the key.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub(crate) enum StepImage {
    /// `image: ghcr.io/x@sha256:…`
    Reference(String),
    /// `image: { build: { … } }`
    Build { build: BuildStep },
}

impl<'de> Deserialize<'de> for StepImage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let v = serde_yaml::Value::deserialize(d)?;
        if let Some(r) = v.as_str() {
            return Ok(StepImage::Reference(r.to_string()));
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wrap {
            build: BuildStep,
        }
        let w = Wrap::deserialize(v).map_err(serde::de::Error::custom)?;
        Ok(StepImage::Build { build: w.build })
    }
}

impl StepImage {
    /// The reference, when the step names one. `None` for a build, whose
    /// reference does not exist until it has run.
    pub(crate) fn reference(&self) -> Option<&str> {
        match self {
            StepImage::Reference(r) => Some(r),
            StepImage::Build { .. } => None,
        }
    }

    pub(crate) fn build(&self) -> Option<&BuildStep> {
        match self {
            StepImage::Build { build } => Some(build),
            StepImage::Reference(_) => None,
        }
    }
}

/// `image: { build: { … } }` (ADR-0137 F4b) — «reusing `kind: Image`».
///
/// The fields are the ones `kind: Image`'s `BuildSpec` already carries and the
/// execution is `build::build_from_spec`, the same function `image::apply`
/// calls. A second build path would be a second set of answers to «what does
/// `noCache` mean here», which is the kind of divergence this engine spends
/// its tests preventing.
///
/// `context` and `file` are resolved INSIDE the run's ephemeral workspace, so
/// a pipeline cannot build from a path on the node that the checked-out source
/// does not contain.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BuildStep {
    /// The tag the built image gets. `${commit}` is substituted with the
    /// commit the run is building.
    pub(crate) tag: String,
    /// The build file, relative to `context`. Defaults the way
    /// `kind: Image` defaults it.
    #[serde(default)]
    pub(crate) file: Option<String>,
    /// Relative to the run's workspace. Defaults to the workspace root.
    #[serde(default)]
    pub(crate) context: Option<String>,
    #[serde(default, rename = "buildArgs")]
    pub(crate) build_args: Vec<String>,
    #[serde(default, rename = "noCache")]
    pub(crate) no_cache: bool,
    #[serde(default)]
    pub(crate) platform: Option<String>,
    #[serde(default)]
    pub(crate) target: Option<String>,
}

/// The one placeholder a step may write today, and what it means.
///
/// `${digest}` appears in the ADR's example beside `produces:`, and neither is
/// built: both belong to `publish by digest`. They are refused BY NAME rather
/// than left to fail later, because an unsubstituted `${digest}` reaches the
/// image resolver as a literal and comes back as «no such image
/// `web@${digest}`» — an error about a registry lookup, for an author whose
/// mistake was using a feature that has not arrived.
pub(crate) const STEP_PLACEHOLDERS: &[&str] = &["${commit}"];

/// `admit: { image, against }` (ADR-0137 F4b).
///
/// `against` names the Kind doing the judging and **not a choice among
/// policies**: `RuntimePolicy` is a node-wide singleton — `cmd/policy.rs`
/// resolves it to one `<root>/policy.json`, and `SecurityPolicy` carries no
/// name field at all, so there is nothing for a name to select. It is still
/// required, and still checked for its form, because a step that wrote
/// `against: NetworkPolicy/x` meant something this does not do.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AdmitStep {
    /// The image to judge, resolved or pulled the way a `scan` step's is.
    pub(crate) image: String,
    /// `RuntimePolicy/<name>`. The prefix is the part that is enforced.
    pub(crate) against: String,
}

/// The one Kind `admit.against` may name. A closed set of one, published, for
/// the same reason every other closed set here is: a name outside it is a step
/// whose author expected a different judgement.
pub(crate) const ADMIT_AGAINST_KIND: &str = "RuntimePolicy";

/// `publish: { image, to, by }` (ADR-0137 F4b).
///
/// The image is named EXPLICITLY, as `scan.image` and `admit.image` are, and
/// not taken from whatever step this one `needs`. The ADR's example omits it
/// because the step before happens to build the image; "the image of the step
/// I need" is a coupling that cannot be read off the step, and a pipeline with
/// two `needs` would have made it undefined.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublishStep {
    /// The image to publish, resolved or pulled the way a `scan` step's is.
    pub(crate) image: String,
    /// Where it goes, **reference included**: `registry/repo:tag`. `${commit}`
    /// is substituted.
    ///
    /// A bare repository is refused by name. `parse_reference` resolves a
    /// reference-less target to **`latest`** (measured), so `to:
    /// registry.internal/apps/web` would publish every run of every
    /// commit over one moving tag — the mutable reference D4 spends three
    /// guards avoiding. The engine knows which tag the author meant no better
    /// than the author does, so it asks instead of picking.
    pub(crate) to: String,
    /// What the step REPORTS: `digest`, the registry's manifest digest.
    ///
    /// `by` does not choose whether a tag is written — a registry publishes
    /// under a reference or not at all, and `to` carries it. It names which
    /// identifier the run records and the release record will name, and
    /// `digest` is the only answer this engine gives: a tag can move under a
    /// release, which is the thing D4 guard 1 exists to prevent. `by: tag` is
    /// therefore refused by name rather than accepted and then contradicted.
    #[serde(default = "publish_by_digest")]
    #[schemars(extend("enum" = ["digest"]))]
    pub(crate) by: String,
}

fn publish_by_digest() -> String {
    "digest".into()
}

/// The closed set `publish.by` draws from. One value, published, for the same
/// reason the other closed sets here are: a value outside it is a step whose
/// author expected a different identifier.
pub(crate) const PUBLISH_BY: &[&str] = &["digest"];

/// A release name, which becomes a path component of the record
/// (`<root>/releases/<ns>.<release>/`). The same rule `delonix-state` applies
/// to a pipeline's name, checked here so the refusal names the field and the
/// decision instead of surfacing as an invalid-name error from the store.
fn is_release_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct ProposeSpec {
    /// The `GitOpsSource` that applies what this pipeline produces.
    pub(crate) to: String,
    /// D4: `release` by default, `commit` by explicit opt-in — and those two
    /// names are the whole set. A third value used to be STORED: the field is a
    /// free `String`, so `as: comit` parsed, reached a record, and then read
    /// back as neither of the two things the author could have meant. D4 is a
    /// decision about what a run PROPOSES, so a value outside the pair is a
    /// pipeline whose proposal is undefined, not a typo to round off; the
    /// default would quietly make it `release`, which is exactly the silent
    /// divergence guardrail #6 forbids. Refused by name, like `secretEnv`.
    ///
    /// The `#[schemars]` literal publishes the same pair, so a client
    /// validating the manifest gets the same answer as the engine — kept in
    /// step with `PROPOSE_AS_CHOICES` by
    /// `the_published_schema_offers_the_same_propose_as_values_as_the_code`.
    #[serde(default = "propose_as_release")]
    #[schemars(extend("enum" = ["release", "commit"]))]
    pub(crate) r#as: String,
}

fn propose_as_release() -> String {
    "release".into()
}

/// The two names `propose.as` accepts (D4). A closed set, not a hint.
pub(crate) const PROPOSE_AS_CHOICES: &[&str] = &["release", "commit"];

/// The two forges F6 can write a status to. A closed set for the same reason:
/// `forge` is PARSED and STORED now and READ by F6, so an unknown name stored
/// today becomes a pipeline that silently writes its status nowhere the day F6
/// lands.
pub(crate) const FORGE_KIND_CHOICES: &[&str] = &["github", "gitlab"];

/// F5 — the single end-to-end state. The `dead_code` allow is GONE, because the
/// phase that reads a block is the phase that removes it, and this is that
/// phase.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ObserveSpec {
    /// The `GitOpsSource` to watch, as a BARE name — the spelling the ADR
    /// writes, and deliberately not `propose.to`'s `GitOpsSource/<name>`: this
    /// field names a source to read, while `propose.to` names a Kind and a
    /// name because a proposal has to say what sort of thing it is addressed
    /// to. It must resolve to the SAME source: observing one source while
    /// proposing to another is a run waiting on something it did not cause,
    /// which would go green or red for reasons that have nothing to do with it.
    #[serde(rename = "gitopsSource")]
    pub(crate) gitops_source: String,
    /// `plan-empty`, and nothing else. The state the ADR's gate names: green
    /// only once that stack's plan is empty.
    #[serde(default = "observe_until_plan_empty")]
    #[schemars(extend("enum" = ["plan-empty"]))]
    pub(crate) until: String,
    /// How long to wait for it. The run's own `safety.timeout` bounds the
    /// steps; this bounds the wait after them.
    #[serde(default)]
    pub(crate) timeout: Option<String>,
    /// How long the plan must stay empty **continuously** before the run is
    /// green — ADR-0143's second mitigation, Kargo's `requiredSoakTime`.
    ///
    /// Absent is zero, which is byte-for-byte the behaviour before this field:
    /// green at the first pass with an empty plan. With a value, the observer
    /// keeps reading, and anything that is not «synced with an empty plan»
    /// **restarts** the window — that is what «continuously occupied» has to
    /// mean, and a soak that merely totalled up empty moments would go green
    /// for a source that flapped.
    ///
    /// It must be shorter than `timeout`, which bounds the whole wait: a soak
    /// at least as long as the window it lives in could never elapse inside it.
    #[serde(default)]
    pub(crate) soak: Option<String>,
}

/// The closed set `observe.until` draws from. One value: a run is green only
/// when the plan is empty, and a value outside the set is a pipeline whose
/// author expected a different definition of «landed».
pub(crate) const OBSERVE_UNTIL: &[&str] = &["plan-empty"];

/// How long `observe` waits when the block names no timeout.
pub(crate) const OBSERVE_DEFAULT_TIMEOUT: &str = "15m";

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
        /// Run only when the ref moved since the last recorded run — what the timer's pass runs. Suspended, already running or unmoved: exit 0, saying which.
        #[arg(long)]
        if_moved: bool,
    },
    /// Show each pipeline's timer and last run: the commit it ran, the result and when.
    Status {
        /// One pipeline; omitted, every pipeline.
        name: Option<String>,
        /// Only this namespace.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// Stop a pipeline's timed runs without a commit (a local marker outside the spec).
    Suspend {
        /// The pipeline's name.
        name: String,
        /// The pipeline's namespace.
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
    },
    /// Lift a suspend: the next fire fetches the ref again.
    Resume {
        /// The pipeline's name.
        name: String,
        /// The pipeline's namespace.
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
    },
    /// Show what this node has released: each digest, the commit it came from and the run that published it.
    ///
    /// Reads the append-only release records a publish step's `release:` writes
    /// (ADR-0137 D4). The newest is first, and nothing here is live by itself:
    /// a release is applied by the `GitOpsSource` the pipeline proposes to, so
    /// `gitops status` is what says which of these is running.
    Releases {
        /// One release; omitted, every release this node holds.
        name: Option<String>,
        /// Only this namespace.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// Translate a GitHub Actions workflow into a `kind: Pipeline`, refusing by name what it cannot honour.
    ///
    /// No compatibility with Actions is promised: this writes the document an
    /// author can read, apply and own, and REFUSES — naming each one — every
    /// construct it cannot honour. The refusal list is the point: it says in
    /// ten seconds whether a workflow fits. Nothing is fetched and nothing is
    /// applied; the document goes to stdout (ADR-0137 F7).
    Import {
        /// The workflow file, e.g. `.github/workflows/ci.yml`.
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: PathBuf,
        /// Which job to translate. Required when the workflow has more than one.
        #[arg(long)]
        job: Option<String>,
        /// The Pipeline's name. Default: the job's id.
        #[arg(long)]
        name: Option<String>,
        /// The Pipeline's namespace.
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// The repository the pipeline checks out — a Pipeline fetches its own source, which a workflow file does not name.
        #[arg(long = "source-url", value_name = "URL")]
        source_url: String,
        /// The ref to build.
        #[arg(long = "ref", value_name = "REF", default_value = "refs/heads/main")]
        git_ref: String,
        /// The `GitOpsSource` the pipeline proposes to — required, because a Pipeline never applies (ADR-0137 D1).
        #[arg(long = "propose-to", value_name = "GitOpsSource/NAME")]
        propose_to: String,
    },
}

/// Dispatches `delonix pipeline <action>`.
pub fn run(action: PipelineCmd) -> Result<()> {
    match action {
        PipelineCmd::Run {
            name,
            namespace,
            if_moved,
        } => super::pipeline_run::run(&namespace, &name, if_moved),
        PipelineCmd::Status {
            name,
            namespace,
            output,
        } => status(name.as_deref(), namespace.as_deref(), output),
        PipelineCmd::Suspend { name, namespace } => suspend(&namespace, &name, true),
        PipelineCmd::Resume { name, namespace } => suspend(&namespace, &name, false),
        PipelineCmd::Releases {
            name,
            namespace,
            output,
        } => releases(name.as_deref(), namespace.as_deref(), output),
        PipelineCmd::Import {
            file,
            job,
            name,
            namespace,
            source_url,
            git_ref,
            propose_to,
        } => super::pipeline_import::import(
            &file,
            job.as_deref(),
            name.as_deref(),
            &namespace,
            &source_url,
            &git_ref,
            &propose_to,
        ),
    }
}

/// `pipeline suspend` / `pipeline resume`: the marker beside the runs. The
/// pipeline must exist — a marker for a name that has no record would be found
/// by a pipeline created later under that name, suspended from birth.
fn suspend(namespace: &str, name: &str, on: bool) -> Result<()> {
    let root = state_root();
    PipelineStore::open_existing(root.clone())?
        .ok_or_else(|| {
            Error::from(delonix_state::Error::NoSuchPipeline(format!(
                "{namespace}/{name}"
            )))
        })?
        .load(namespace, name)
        .map_err(Error::from)?;
    let marker = super::pipeline_run::suspend_marker(&root, namespace, name);
    let who = format!("{namespace}/{name}");
    if on {
        if let Some(dir) = marker.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&marker, b"")?;
        delonix_node::events::emit(&root, "pipeline", "suspend", &who, name, None);
        println!(
            "{}",
            super::po::tf(
                "pipeline/{ns}.{name}: suspended — its timer fetches nothing until `delonix pipeline resume {name} -n {ns}`",
                &[("ns", namespace), ("name", name)],
            )
        );
    } else {
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        delonix_node::events::emit(&root, "pipeline", "resume", &who, name, None);
        println!(
            "{}",
            super::po::tf(
                "pipeline/{ns}.{name}: resumed — the next fire fetches {gitref}",
                &[
                    ("ns", namespace),
                    ("name", name),
                    ("gitref", &source_ref(&root, namespace, name))
                ],
            )
        );
    }
    Ok(())
}

/// The ref a stored pipeline watches, for a message.
fn source_ref(root: &Path, namespace: &str, name: &str) -> String {
    PipelineStore::open_existing(root.to_path_buf())
        .ok()
        .flatten()
        .and_then(|st| st.load(namespace, name).ok())
        .and_then(|rec| serde_json::from_value::<PipelineSpec>(rec.spec).ok())
        .map(|spec| spec.source.git_ref)
        .unwrap_or_else(|| "its ref".into())
}

#[derive(serde::Serialize)]
struct StatusRow {
    namespace: String,
    name: String,
    #[serde(rename = "ref")]
    git_ref: String,
    interval: String,
    /// What systemd says — enabled AND active — not what the files say.
    timer: bool,
    suspended: bool,
    last_run: Option<LastRunRow>,
}

#[derive(serde::Serialize)]
struct LastRunRow {
    run_id: String,
    result: String,
    commit: String,
    finished_unix: u64,
}

#[derive(serde::Serialize)]
struct ReleaseRow {
    namespace: String,
    release: String,
    digest: String,
    image: String,
    commit: String,
    pipeline: String,
    run_id: String,
    step: String,
    source_url: String,
    source_ref: String,
    created_unix: u64,
}

/// The rows `releases` prints, gathered and ordered. Separate from the command
/// so the filtering and the ordering can be tested against a store in a
/// temporary directory, without an environment variable deciding
/// `state_root()` under a parallel test run.
fn release_rows(
    store: &delonix_state::release::ReleaseStore,
    name: Option<&str>,
    namespace: Option<&str>,
) -> Vec<ReleaseRow> {
    let mut rows: Vec<ReleaseRow> = Vec::new();
    for (ns, rel) in store.releases() {
        if name.is_some_and(|n| rel != n) || namespace.is_some_and(|n| ns != n) {
            continue;
        }
        rows.extend(store.list(&ns, &rel).into_iter().map(|r| ReleaseRow {
            namespace: r.namespace,
            release: r.release,
            digest: r.digest,
            image: r.image,
            commit: r.commit,
            pipeline: r.pipeline,
            run_id: r.run_id,
            step: r.step,
            source_url: r.source_url,
            source_ref: r.source_ref,
            created_unix: r.created_unix,
        }));
    }
    // Newest first ACROSS releases too, not only within one: the store orders
    // a single release's records and this merges several.
    rows.sort_by(|a, b| {
        b.created_unix.cmp(&a.created_unix).then_with(|| {
            (a.namespace.as_str(), a.release.as_str()).cmp(&(&b.namespace, &b.release))
        })
    });
    rows
}

/// `delonix pipeline releases` — ADR-0137 D4 guard 3.
///
/// The guard says «what is live, and from which commit» must stay answerable
/// **from the node alone**. The records have held the answer since the release
/// store landed and nothing could read them, which is a guard met on paper. This
/// is the reading side.
///
/// It says *released*, never *live*: a release is applied by the `GitOpsSource`
/// the pipeline proposes to (D1), so a record here is what was offered, and
/// `gitops status` is what took it.
fn releases(
    name: Option<&str>,
    namespace: Option<&str>,
    format: output::OutputFormat,
) -> Result<()> {
    let root = state_root();
    let rows = match delonix_state::release::ReleaseStore::open_existing(root.clone())? {
        Some(store) => release_rows(&store, name, namespace),
        None => Vec::new(),
    };
    // A name that matches nothing is NOT an empty table: an operator asking
    // about `web` and shown a header has no way to tell «released nothing yet»
    // from «misspelled it».
    if let (Some(n), true) = (name, rows.is_empty()) {
        // NOT `NoSuchPipeline`: a release is not a pipeline, and the sentence
        // that enum writes («no such pipeline …») would send an operator to
        // look for the wrong thing.
        return Err(Error::NotFound(super::po::tf(
            "release '{release}'{ns} — no run has published one under that name (delonix pipeline releases lists them)",
            &[
                ("release", n),
                (
                    "ns",
                    &namespace
                        .map(|x| format!(" in namespace '{x}'"))
                        .unwrap_or_default(),
                ),
            ],
        )));
    }
    let format = super::config::resolve_output(&root, format);
    if format == output::OutputFormat::Json {
        return output::print_json(&rows);
    }
    let mut t = output::Table::new(&[
        "NAMESPACE",
        "RELEASE",
        "DIGEST",
        "COMMIT",
        "PIPELINE",
        "RUN",
        "AGE",
    ]);
    for r in rows {
        t.row(vec![
            r.namespace,
            r.release,
            // The algorithm and enough hex to be recognised; the whole digest is
            // in `-o json`, which is what a script reads.
            r.digest[..r.digest.len().min(19)].to_string(),
            r.commit[..r.commit.len().min(12)].to_string(),
            r.pipeline,
            r.run_id,
            output::fmt_age(r.created_unix),
        ]);
    }
    t.print();
    Ok(())
}

/// `delonix pipeline status`.
fn status(name: Option<&str>, namespace: Option<&str>, format: output::OutputFormat) -> Result<()> {
    let root = state_root();
    let records = match PipelineStore::open_existing(root.clone())? {
        Some(store) => store.list(),
        None => Vec::new(),
    };
    let rows: Vec<StatusRow> = records
        .into_iter()
        .filter(|r| name.is_none_or(|n| r.name == n))
        .filter(|r| namespace.is_none_or(|n| r.namespace == n))
        .map(|r| {
            let spec = serde_json::from_value::<PipelineSpec>(r.spec.clone()).ok();
            StatusRow {
                git_ref: spec
                    .as_ref()
                    .map(|s| s.source.git_ref.clone())
                    .unwrap_or_default(),
                interval: spec
                    .as_ref()
                    .map(|s| s.source.interval.clone())
                    .unwrap_or_default(),
                timer: super::gitops::pass_timer_live(
                    super::gitops::TimerOwner::Pipeline,
                    &r.namespace,
                    &r.name,
                ),
                suspended: super::pipeline_run::suspend_marker(&root, &r.namespace, &r.name)
                    .exists(),
                last_run: super::pipeline_run::last_run(&r.namespace, &r.name).map(|l| {
                    LastRunRow {
                        run_id: l.run_id,
                        result: l.result,
                        commit: l.commit,
                        finished_unix: l.finished_unix,
                    }
                }),
                namespace: r.namespace,
                name: r.name,
            }
        })
        .collect();
    if let (Some(n), true) = (name, rows.is_empty()) {
        return Err(delonix_state::Error::NoSuchPipeline(format!(
            "{}/{n}",
            namespace.unwrap_or("default")
        ))
        .into());
    }
    let format = super::config::resolve_output(&root, format);
    if format == output::OutputFormat::Json {
        return output::print_json(&rows);
    }
    let mut t = output::Table::new(&[
        "NAMESPACE",
        "NAME",
        "REF",
        "EVERY",
        "TIMER",
        "LAST RUN",
        "COMMIT",
        "AGE",
    ]);
    for r in rows {
        let timer = if r.suspended {
            super::po::t("suspended").to_string()
        } else if r.timer {
            super::po::t("armed").to_string()
        } else {
            super::po::t("not armed").to_string()
        };
        let (last, commit, age) = match &r.last_run {
            None => (
                super::po::t("never run").to_string(),
                "-".into(),
                "-".into(),
            ),
            Some(l) => (
                format!("{} {}", l.run_id, l.result),
                l.commit[..l.commit.len().min(12)].to_string(),
                output::fmt_age(l.finished_unix),
            ),
        };
        t.row(vec![
            r.namespace,
            r.name,
            r.git_ref,
            r.interval,
            timer,
            last,
            commit,
            age,
        ]);
    }
    t.print();
    Ok(())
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
/// One document's spec problem, for `stack validate` (ADR-0069, addendum
/// 2026-12-16).
///
/// Written in the same slice that added the `admit` step, on purpose:
/// `validate` ran no spec validator at all until that addendum, and adding
/// refusals a `validate` cannot see would be repeating the defect it closed.
/// Parses and then runs the same `validate` the apply runs, so the two cannot
/// answer differently.
pub(crate) fn spec_problem(doc: &ManifestDoc) -> Option<String> {
    let spec: PipelineSpec = match super::manifest::spec_of(doc) {
        Ok(s) => s,
        Err(e) => return Some(e.to_string()),
    };
    validate(&doc.metadata.name, &spec)
        .err()
        .map(|e| e.to_string())
}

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

    // F3 — the timer fires every `interval`, so a value the timer cannot be
    // written with is refused here, at apply, and not at the first fire. The
    // same for `path`: the fetch runs the GitOpsSource's own check on it, and
    // `path: .` — which the example once carried — applied green and then
    // failed EVERY fire with DX-1601 (measured 2026-12-15). The repository
    // root is no `path` at all, as in a GitOpsSource.
    super::gitops::parse_interval(&spec.source.interval)?;
    super::gitops::validate_repo_path(&spec.source.path)?;
    // D1, the form of it: `propose.to` names a GitOpsSource as
    // `GitOpsSource/<name>`. Whether that source EXISTS is the run's question
    // (it is applied in a later layer of the same stack); the form is not, and
    // `to: web` applied green and then failed every fire.
    if spec
        .propose
        .to
        .strip_prefix("GitOpsSource/")
        .is_none_or(|n| n.is_empty())
    {
        return Err(invalid(super::po::tf(
            "Pipeline '{name}': propose.to is '{to}' — it must name a GitOpsSource, as GitOpsSource/<name> (ADR-0137 D1)",
            &[("name", name), ("to", &spec.propose.to)],
        )));
    }

    // F5 — `observe:` watches what the run PROPOSED to. Checked at apply, so a
    // pipeline never gets stored waiting on a source it does not propose to.
    if let Some(obs) = &spec.observe {
        if !OBSERVE_UNTIL.contains(&obs.until.as_str()) {
            return Err(invalid(super::po::tf(
                "Pipeline '{name}': observe.until is '{value}' — this engine waits for {known}, the state the run's own proposal reaches (ADR-0137 F5)",
                &[
                    ("name", name),
                    ("value", &obs.until),
                    ("known", &OBSERVE_UNTIL.join(", ")),
                ],
            )));
        }
        let window = match &obs.timeout {
            Some(t) => super::gitops::parse_duration(t, "observe.timeout")?,
            None => super::gitops::parse_duration(OBSERVE_DEFAULT_TIMEOUT, "observe.timeout")?,
        };
        // ADR-0143's soak. Refused here rather than at the run, because a soak
        // at least as long as the window it lives in can NEVER elapse inside
        // it: the run would wait out the whole timeout and then report «did not
        // reach an empty plan», which is a lie about a plan that was empty the
        // entire time.
        if let Some(t) = &obs.soak {
            let soak = super::gitops::parse_duration(t, "observe.soak")?;
            if soak >= window {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}': observe.soak is '{soak}' and observe.timeout is '{timeout}' — the soak must be shorter, or the wait it lives in ends before it can elapse (ADR-0143)",
                    &[
                        ("name", name),
                        ("soak", t),
                        (
                            "timeout",
                            obs.timeout.as_deref().unwrap_or(OBSERVE_DEFAULT_TIMEOUT),
                        ),
                    ],
                )));
            }
        }
        // The bare name has to be the same source `propose.to` names. A run
        // that observes a DIFFERENT source goes green or red for reasons that
        // have nothing to do with it — the worst shape a status can take,
        // because it is wrong while looking answered.
        let proposed = spec
            .propose
            .to
            .strip_prefix("GitOpsSource/")
            .unwrap_or_default();
        if obs.gitops_source != proposed {
            return Err(invalid(super::po::tf(
                "Pipeline '{name}': observe.gitopsSource is '{observed}' but propose.to is '{to}' — a run waits on what it proposed, so these name one source (ADR-0137 F5)",
                &[
                    ("name", name),
                    ("observed", &obs.gitops_source),
                    ("to", &spec.propose.to),
                ],
            )));
        }
    }

    // D4 — `propose.as` is the pair, not a prefix of it. Refused before the
    // document reaches a record, so no stored pipeline ever carries a proposal
    // nobody can resolve.
    if !PROPOSE_AS_CHOICES.contains(&spec.propose.r#as.as_str()) {
        return Err(invalid(super::po::tf(
            "Pipeline '{name}': propose.as '{as}' is not one of release, commit — a run proposes a release record by default and a commit by explicit opt-in, and nothing else (ADR-0137 D4)",
            &[("name", name), ("as", &spec.propose.r#as)],
        )));
    }

    // The same rule for the forge's name, for the same reason: stored now, read
    // by F6, and an unknown name would be a status written nowhere.
    if let Some(forge) = &spec.forge {
        if !FORGE_KIND_CHOICES.contains(&forge.kind.as_str()) {
            return Err(invalid(super::po::tf(
                "Pipeline '{name}': forge.kind '{kind}' is not one of github, gitlab — a forge this engine cannot write a status to is refused, not stored (ADR-0137 D6 objection 4)",
                &[("name", name), ("kind", &forge.kind)],
            )));
        }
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

        // F7 — a container action. The refusal list IS the product here: the
        // ADR promises no Actions compatibility, so every construct this
        // cannot honour is named rather than dropped (guardrail #6).
        match (&s.uses, s.with.is_empty()) {
            (None, false) => {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': with: is the inputs of a container action — this step has no uses: to give them to (ADR-0137 F7)",
                    &[("name", name), ("step", &s.name)],
                )));
            }
            (Some(uses), _) => {
                let Some(reference) = container_action(uses) else {
                    return Err(invalid(super::po::tf(
                        "Pipeline '{name}', step '{step}': uses '{uses}' is not a container action — this engine runs `uses: docker://<reference>` and nothing else; a JavaScript action needs a node runtime in the image and the marketplace egress a confined site has not got (ADR-0137 F7)",
                        &[("name", name), ("step", &s.name), ("uses", uses)],
                    )));
                };
                // A container action IS its image and runs its own entrypoint,
                // so the two fields that would say otherwise are refused: an
                // author who wrote `run:` beside `uses:` believed their command
                // would replace it, and one who wrote `image:` believed the
                // action would run somewhere else.
                let extra = [
                    ("image", s.image.is_some()),
                    ("run", s.run.is_some()),
                    ("scan", s.scan.is_some()),
                    ("admit", s.admit.is_some()),
                    ("publish", s.publish.is_some()),
                ];
                if let Some((field, _)) = extra.iter().find(|(_, set)| *set) {
                    return Err(invalid(super::po::tf(
                        "Pipeline '{name}', step '{step}': a container action runs its own entrypoint — drop '{field}' (its image is the uses: reference)",
                        &[("name", name), ("step", &s.name), ("field", field)],
                    )));
                }
                // D8 reaches it like any other step reference: with the scheme
                // off, what is left is an image this node has to resolve.
                if spec.mode == Mode::Attached && !reference.contains("@sha256:") {
                    return Err(invalid(super::po::tf(
                        "Pipeline '{name}', step '{step}': mode: attached requires an image digest, '{image}' is a tag (ADR-0137 D8)",
                        &[("name", name), ("step", &s.name), ("image", reference)],
                    )));
                }
            }
            (None, true) => {}
        }

        // F4a — a scan step runs nothing, so what only a running step reads is
        // refused by name rather than ignored: an author who wrote `run:` beside
        // `scan:` believed something would run.
        if let Some(scan) = &s.scan {
            let extra = [
                ("image", s.image.is_some()),
                ("run", s.run.is_some()),
                ("cache", !s.cache.is_empty()),
                ("secretFiles", !s.secret_files.is_empty()),
            ];
            if let Some((field, _)) = extra.iter().find(|(_, set)| *set) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': a scan step runs nothing — drop '{field}' (its image is scan.image)",
                    &[("name", name), ("step", &s.name), ("field", field)],
                )));
            }
            if delonix_scanner::Severity::parse(&scan.fail_on).is_none() {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': scan.failOn is '{value}' — one of low, medium, high, critical (ADR-0137 D6)",
                    &[("name", name), ("step", &s.name), ("value", &scan.fail_on)],
                )));
            }
            if spec.mode == Mode::Attached && !scan.image.contains("@sha256:") {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': mode: attached requires an image digest, '{image}' is a tag (ADR-0137 D8)",
                    &[("name", name), ("step", &s.name), ("image", &scan.image)],
                )));
            }
        }

        // F4b — an admit step runs nothing either, and the same four fields
        // are refused for the same reason: an author who wrote `run:` beside
        // `admit:` believed something would run.
        if let Some(admit) = &s.admit {
            let extra = [
                ("image", s.image.is_some()),
                ("run", s.run.is_some()),
                ("cache", !s.cache.is_empty()),
                ("secretFiles", !s.secret_files.is_empty()),
            ];
            if let Some((field, _)) = extra.iter().find(|(_, set)| *set) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': an admit step runs nothing — drop '{field}' (its image is admit.image)",
                    &[("name", name), ("step", &s.name), ("field", field)],
                )));
            }
            if s.scan.is_some() {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': a step is a scan or an admit, not both — they answer different questions and only one of them could report its verdict",
                    &[("name", name), ("step", &s.name)],
                )));
            }
            // `against` names the Kind that judges. The name after the slash
            // selects NOTHING — `RuntimePolicy` is a node-wide singleton and
            // `SecurityPolicy` has no name field — but the Kind is enforced,
            // because `against: NetworkPolicy/x` is a step whose author
            // expected a judgement this does not make.
            let kind = admit.against.split('/').next().unwrap_or("");
            if kind != ADMIT_AGAINST_KIND || !admit.against.contains('/') {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': admit.against is '{against}' — it must name RuntimePolicy, as RuntimePolicy/<name> (ADR-0137 F4b)",
                    &[
                        ("name", name),
                        ("step", &s.name),
                        ("against", &admit.against),
                    ],
                )));
            }
            if spec.mode == Mode::Attached && !admit.image.contains("@sha256:") {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': mode: attached requires an image digest, '{image}' is a tag (ADR-0137 D8)",
                    &[("name", name), ("step", &s.name), ("image", &admit.image)],
                )));
            }
        }

        // F4b — a publish step runs nothing either. Same four fields, same
        // reason, and the same refusal of a second verdict in one step.
        if let Some(publish) = &s.publish {
            let extra = [
                ("image", s.image.is_some()),
                ("run", s.run.is_some()),
                ("cache", !s.cache.is_empty()),
                ("secretFiles", !s.secret_files.is_empty()),
            ];
            if let Some((field, _)) = extra.iter().find(|(_, set)| *set) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': a publish step runs nothing — drop '{field}' (its image is publish.image)",
                    &[("name", name), ("step", &s.name), ("field", field)],
                )));
            }
            if let Some(other) = [("scan", s.scan.is_some()), ("admit", s.admit.is_some())]
                .iter()
                .find(|(_, set)| *set)
                .map(|(n, _)| *n)
            {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': a step is a publish or a {other}, not both — each reports one verdict and only one of them could be this step's",
                    &[("name", name), ("step", &s.name), ("other", other)],
                )));
            }
            if !PUBLISH_BY.contains(&publish.by.as_str()) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': publish.by is '{value}' — this engine publishes {known}, because a tag can move under a release (ADR-0137 D4)",
                    &[
                        ("name", name),
                        ("step", &s.name),
                        ("value", &publish.by),
                        ("known", &PUBLISH_BY.join(", ")),
                    ],
                )));
            }
            // A target with no reference is resolved to `latest` by
            // `parse_reference`, so it is refused here instead of publishing a
            // moving tag that nobody wrote.
            let last = publish.to.rsplit('/').next().unwrap_or("");
            if !last.contains(':') && !last.contains('@') {
                // The example is a PARAMETER and not part of the msgid:
                // `po::tf` substitutes `{key}` from the pairs, so a literal
                // `${commit}` written in the text would be read as a key named
                // `commit`. Found by the test below, which asserted on the
                // sentence an author reads and got `${{commit}}`.
                let example = format!("{}:${{commit}}", publish.to);
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': publish.to is '{to}', a repository with no reference — it would publish as ':latest'; write the reference, e.g. '{example}' (ADR-0137 D4)",
                    &[
                        ("name", name),
                        ("step", &s.name),
                        ("to", &publish.to),
                        ("example", &example),
                    ],
                )));
            }
            if spec.mode == Mode::Attached && !publish.image.contains("@sha256:") {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': mode: attached requires an image digest, '{image}' is a tag (ADR-0137 D8)",
                    &[("name", name), ("step", &s.name), ("image", &publish.image)],
                )));
            }
        }

        // D4 — `release:` records a DIGEST, and only a publish step has one.
        if let Some(release) = &s.release {
            if s.publish.is_none() {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': release '{release}' needs a publish step — a release record is named by the digest a publish reports, and this step reports none (ADR-0137 D4)",
                    &[("name", name), ("step", &s.name), ("release", release)],
                )));
            }
            // The name becomes a path component of the record, so it follows
            // the same segment rule the pipeline store uses for a pipeline's.
            if !is_release_name(release) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': release '{release}' is not a name — lowercase letters, digits and '-', at most 63, not starting or ending with '-' (ADR-0137 D4)",
                    &[("name", name), ("step", &s.name), ("release", release)],
                )));
            }
        }

        // D8 — a digest in attached, a tag tolerated in native. A rule about
        // REFERENCES: a build produces the digest rather than naming one, so
        // there is nothing here for it to be pinned to.
        if let Some(image) = s.image.as_ref().and_then(StepImage::reference) {
            if spec.mode == Mode::Attached && !image.contains("@sha256:") {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': mode: attached requires an image digest, '{image}' is a tag (ADR-0137 D8)",
                    &[("name", name), ("step", &s.name), ("image", image)],
                )));
            }
        }

        // F4b — a build step builds and then runs what it built, so `run:` is
        // allowed beside it; what is NOT allowed is a placeholder that has no
        // meaning yet. `${digest}` is in the ADR's example beside `produces:`
        // and both belong to `publish by digest`: left alone, an
        // unsubstituted `${digest}` reaches the image resolver as a literal
        // and returns «no such image», which sends the author to look at a
        // registry when the answer is that the feature has not arrived.
        let placeholders = |text: &str, field: &str| -> Result<()> {
            let mut rest = text;
            while let Some(i) = rest.find("${") {
                let Some(j) = rest[i..].find('}') else { break };
                let ph = &rest[i..i + j + 1];
                if !STEP_PLACEHOLDERS.contains(&ph) {
                    return Err(invalid(super::po::tf(
                        "Pipeline '{name}', step '{step}': {field} writes '{ph}', which this engine does not substitute — the ones it does: {known} (ADR-0137 F4b)",
                        &[
                            ("name", name),
                            ("step", &s.name),
                            ("field", field),
                            ("ph", ph),
                            ("known", &STEP_PLACEHOLDERS.join(", ")),
                        ],
                    )));
                }
                rest = &rest[i + j + 1..];
            }
            Ok(())
        };
        if let Some(b) = s.image.as_ref().and_then(StepImage::build) {
            placeholders(&b.tag, "image.build.tag")?;
            if b.tag.trim().is_empty() {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': image.build.tag is empty — the built image needs a name to be scanned, admitted or run",
                    &[("name", name), ("step", &s.name)],
                )));
            }
            for (field, path) in [("context", &b.context), ("file", &b.file)] {
                if let Some(v) = path {
                    if v.starts_with('/') || v.split('/').any(|c| c == "..") {
                        return Err(invalid(super::po::tf(
                            "Pipeline '{name}', step '{step}': image.build.{field} is '{path}' — it must be a relative path inside the run's workspace, without '..'",
                            &[
                                ("name", name),
                                ("step", &s.name),
                                ("field", field),
                                ("path", v),
                            ],
                        )));
                    }
                }
            }
        }
        for (field, text) in [
            ("scan.image", s.scan.as_ref().map(|x| x.image.as_str())),
            ("admit.image", s.admit.as_ref().map(|x| x.image.as_str())),
            ("image", s.image.as_ref().and_then(StepImage::reference)),
            (
                "publish.image",
                s.publish.as_ref().map(|x| x.image.as_str()),
            ),
            ("publish.to", s.publish.as_ref().map(|x| x.to.as_str())),
        ] {
            if let Some(t) = text {
                // `<name>@${digest}` is a REFERENCE to a produced artefact, not
                // a placeholder in text, and the sweep must not report it as an
                // unsubstituted `${digest}`. Which artefacts exist, and which
                // this step may reach, is checked below — the sweep only says
                // whether the SHAPE is one the engine understands. `publish.to`
                // is deliberately not exempt: it is a registry reference, not a
                // local one, and an artefact name says nothing about where it
                // should be pushed.
                if field != "publish.to" && produced_artefact(t).is_some() {
                    continue;
                }
                placeholders(t, field)?;
            }
        }

        // F4b — `produces:` declares the artefact. Only a build makes a digest,
        // so only a build may name one.
        if let Some(produces) = &s.produces {
            if s.image.as_ref().and_then(StepImage::build).is_none() {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': produces '{produces}', but the step does not build an image — only a build makes a digest for a name to stand for (ADR-0137 F4b)",
                    &[("name", name), ("step", &s.name), ("produces", produces)],
                )));
            }
            let Some(artefact) = produced_artefact(produces) else {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': produces is '{produces}' — it must be written '<name>{suffix}', the form a later step repeats to refer to it (ADR-0137 F4b)",
                    &[
                        ("name", name),
                        ("step", &s.name),
                        ("produces", produces),
                        ("suffix", PRODUCES_SUFFIX),
                    ],
                )));
            };
            if !valid_artefact_name(artefact) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': produces the artefact '{artefact}', which is not a name an image can be pushed under — lowercase letters, digits, '-', '_', '.' and '/' (ADR-0137 F4b)",
                    &[("name", name), ("step", &s.name), ("artefact", artefact)],
                )));
            }
        }
    }

    // Which step produced which artefact. Built before the references are
    // checked, because a step may refer to an artefact declared LATER in the
    // document as long as it `needs` the step that declares it — the order of
    // the list is not the order of the run.
    let mut produced: BTreeMap<&str, &str> = BTreeMap::new();
    for s in &spec.steps {
        if let Some(artefact) = s.produces.as_deref().and_then(produced_artefact) {
            if let Some(first) = produced.insert(artefact, s.name.as_str()) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}': steps '{first}' and '{step}' both produce '{artefact}' — a name refers to ONE artefact, or a later step cannot say which it meant",
                    &[
                        ("name", name),
                        ("first", first),
                        ("step", &s.name),
                        ("artefact", artefact),
                    ],
                )));
            }
        }
    }

    // A reference to an artefact is only honest if the step that produces it
    // has ALREADY run. `needs` is the only thing that orders steps, so the
    // producing step must be in this one's transitive `needs` — not merely
    // somewhere in the pipeline. Checked before the cycle check below, which is
    // safe: `reaches` is a bounded walk that cannot loop.
    //
    // There is NO check for a step referring to its own artefact, because the
    // shape cannot be written: `produces:` needs a build, and a build is already
    // refused beside `scan:`, `admit:`, `publish:` and an `image:` reference —
    // the four fields a reference could appear in. A check with no subject
    // beats a check that always passes, which is the rule D7 applied to guard 2.
    for s in &spec.steps {
        for (field, text) in [
            ("scan.image", s.scan.as_ref().map(|x| x.image.as_str())),
            ("admit.image", s.admit.as_ref().map(|x| x.image.as_str())),
            ("image", s.image.as_ref().and_then(StepImage::reference)),
            (
                "publish.image",
                s.publish.as_ref().map(|x| x.image.as_str()),
            ),
        ] {
            let Some(artefact) = text.and_then(produced_artefact) else {
                continue;
            };
            let Some(&producer) = produced.get(artefact) else {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': {field} refers to the artefact '{artefact}', which no step of this pipeline produces — a step that builds it writes `produces: {artefact}{suffix}` (ADR-0137 F4b)",
                    &[
                        ("name", name),
                        ("step", &s.name),
                        ("field", field),
                        ("artefact", artefact),
                        ("suffix", PRODUCES_SUFFIX),
                    ],
                )));
            };
            if !reaches(&spec.steps, &s.name, producer) {
                return Err(invalid(super::po::tf(
                    "Pipeline '{name}', step '{step}': {field} refers to '{artefact}', produced by step '{producer}', which this step does not need — add '{producer}' to its needs, or nothing orders the two (ADR-0137 F4b)",
                    &[
                        ("name", name),
                        ("step", &s.name),
                        ("field", field),
                        ("artefact", artefact),
                        ("producer", producer),
                    ],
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

/// Whether `from` transitively needs `target`. PURE.
///
/// Breadth-first with a visited set, so a cycle (which `first_cycle` reports
/// separately, and which a manifest can perfectly well contain while this runs)
/// terminates instead of hanging. A step that is not in the list contributes no
/// edges rather than being an error here: `needs` naming nothing is reported by
/// its own check, with its own sentence.
fn reaches(steps: &[StepSpec], from: &str, target: &str) -> bool {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut queue: Vec<&str> = vec![from];
    while let Some(cur) = queue.pop() {
        if !seen.insert(cur) {
            continue;
        }
        let Some(step) = steps.iter().find(|s| s.name == cur) else {
            continue;
        };
        for n in &step.needs {
            if n == target {
                return true;
            }
            queue.push(n.as_str());
        }
    }
    false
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

/// Applies the `kind: Pipeline` documents (called by `stack apply`): the
/// record, then the timer (F3). No step runs at apply time — the first run is
/// the timer's first fire, or `delonix pipeline run`.
pub fn apply(docs: &[ManifestDoc], _base: &Path) -> Result<()> {
    for doc in manifest::of_kind(docs, k::PIPELINE) {
        apply_one(doc)?;
    }
    Ok(())
}

/// A changed `steps`, `mode`, `proposeTo` or `interval`: applying rewrites the
/// record and the timer, so converging IS applying (the shape of
/// `kind: GitOpsSource`). Without this arm `stack apply` of an edited pipeline
/// failed with «Pipeline/web: no live update path» (measured 2026-12-15 on
/// develop 063f61756, rc=1) after the record had already been rewritten.
pub(crate) fn converge_doc(doc: &ManifestDoc) -> Result<()> {
    apply_one(doc)
}

fn apply_one(doc: &ManifestDoc) -> Result<()> {
    let root = state_root();
    let store = PipelineStore::open(root.clone())?;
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

    // The record first, then the timer: a timer whose fire finds no record
    // would fail every interval, while a record without a timer is what
    // `pipeline status` shows as «not armed» and the next apply re-arms.
    super::gitops::install_pass_timer(
        super::gitops::TimerOwner::Pipeline,
        &root,
        &namespace,
        name,
        super::gitops::parse_interval(&spec.source.interval)?,
    )?;

    let scoped = manifest::scoped_plan_name(&namespace, name);
    let steps = spec.steps.len();
    println!(
        "{}",
        match previous {
            None => super::po::tf(
                "pipeline/{name}: created, {steps} steps — a run each time {gitref} moves, asked every {interval}; `delonix pipeline run` runs it now",
                &[
                    ("name", &scoped),
                    ("steps", &steps.to_string()),
                    ("gitref", &spec.source.git_ref),
                    ("interval", &spec.source.interval),
                ],
            ),
            Some(_) => super::po::tf(
                "pipeline/{name}: updated, {steps} steps, {gitref} asked every {interval}",
                &[
                    ("name", &scoped),
                    ("steps", &steps.to_string()),
                    ("gitref", &spec.source.git_ref),
                    ("interval", &spec.source.interval),
                ],
            ),
        }
    );
    Ok(())
}

/// The fields `stack plan` compares: the mode, where it proposes, the step
/// graph, and — since F3 — the `interval` the timer fires at, which a change
/// re-arms ([`converge_doc`]).
pub(crate) const RECONCILED_PIPELINE_FIELDS: &[&str] = &["mode", "proposeTo", "steps", "interval"];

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
            &spec.source.interval,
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
            fields: fields_of(
                &rec.mode,
                &rec.propose_to,
                &rec.steps,
                &serde_json::from_value::<PipelineSpec>(rec.spec.clone())
                    .map(|s| s.source.interval)
                    .unwrap_or_default(),
            ),
            owner: rec.labels.get(super::reconcile::STACK_LABEL).cloned(),
            last_applied: rec
                .annotations
                .get(super::reconcile::LAST_APPLIED)
                .and_then(|raw| super::reconcile::decode_last_applied(raw)),
            protect: rec.labels.contains_key(super::reconcile::PROTECT),
        })
        .collect())
}

fn fields_of(
    mode: &str,
    propose_to: &str,
    steps: &[String],
    interval: &str,
) -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    f.insert("mode".into(), mode.to_string());
    f.insert("proposeTo".into(), propose_to.to_string());
    f.insert("steps".into(), steps.join(","));
    f.insert("interval".into(), interval.to_string());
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
        store.load(&namespace, &name).map_err(Error::from)?;
        // The timer first, so nothing fires while the rest goes. A timer that
        // cannot be stopped is not left running behind a removed record.
        super::gitops::remove_pass_timer(super::gitops::TimerOwner::Pipeline, &namespace, &name)?;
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
    super::gitops::remove_pass_timer(super::gitops::TimerOwner::Pipeline, namespace, name)?;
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

    /// F4b: a step's `image:` is a REFERENCE or a `build:` block, and both
    /// shapes parse into one field, so «both at once» is not expressible.
    #[test]
    fn a_step_image_is_a_reference_or_a_build() {
        let with = |step: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: b, {step} }}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
        };
        let r = with("image: alpine:3, run: echo ok").unwrap();
        assert_eq!(
            r.steps[0].image.as_ref().unwrap().reference(),
            Some("alpine:3")
        );
        assert!(r.steps[0].image.as_ref().unwrap().build().is_none());

        let b = with("image: { build: { tag: 'web:${commit}', file: Delonixfile } }").unwrap();
        let build = b.steps[0].image.as_ref().unwrap().build().expect("a build");
        assert_eq!(build.tag, "web:${commit}");
        assert_eq!(build.file.as_deref(), Some("Delonixfile"));
        assert_eq!(b.steps[0].image.as_ref().unwrap().reference(), None);
        validate("web", &b).unwrap();

        // D8 is a rule about REFERENCES. A build produces the digest rather
        // than naming one, so `attached` does not demand of it something it
        // cannot have until it has run.
        let attached = spec_of_yaml(
            "  mode: attached\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: b, image: { build: { tag: 'web:1' } } }]\n  propose: { to: GitOpsSource/production }\n  forge: { kind: github, statusRef: Secret/f }\n",
        )
        .unwrap();
        validate("web", &attached).unwrap();

        // An unknown key inside `build:` is refused, not ignored.
        let e = with("image: { build: { tag: 'x', fil: D } }")
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(e.contains("fil"), "names the unknown key: {e}");
    }

    /// F4b `publish by digest`: a publish step runs nothing, names its own
    /// image, and takes `by: digest` and nothing else.
    #[test]
    fn a_publish_step_runs_nothing_and_reports_a_digest() {
        let with = |step: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: p, {step} }}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
        };
        let ok = with("publish: { image: 'web:1', to: 'reg.io/apps/web:1' }").unwrap();
        let publish = ok.steps[0].publish.as_ref().expect("a publish");
        assert_eq!(publish.by, "digest", "digest when it is not written");
        validate("web", &ok).unwrap();

        // The four fields only a RUNNING step reads, each refused by name.
        for field in ["image: x", "run: echo", "cache: [t/]", "secretFiles: [s]"] {
            let e = validate(
                "web",
                &with(&format!(
                    "publish: {{ image: 'web:1', to: 'reg.io/w:1' }}, {field}"
                ))
                .unwrap(),
            )
            .expect_err("a publish step runs nothing")
            .to_string();
            let key = field.split(':').next().unwrap();
            assert!(e.contains(key), "names {key}: {e}");
        }

        // One step, one verdict.
        for other in [
            "scan: { image: 'web:1' }",
            "admit: { image: 'web:1', against: RuntimePolicy/p }",
        ] {
            let e = validate(
                "web",
                &with(&format!(
                    "publish: {{ image: 'web:1', to: 'reg.io/w:1' }}, {other}"
                ))
                .unwrap(),
            )
            .expect_err("a publish is not also a scan or an admit")
            .to_string();
            let key = other.split(':').next().unwrap();
            assert!(e.contains(key), "names the other verdict {key}: {e}");
        }

        // `by` is a closed set of one, and a value outside it is refused by
        // name rather than rounded off to the default.
        let e = validate(
            "web",
            &with("publish: { image: 'web:1', to: 'reg.io/w:1', by: tag }").unwrap(),
        )
        .expect_err("a tag can move under a release")
        .to_string();
        assert!(e.contains("tag") && e.contains("digest"), "{e}");

        // An unknown key inside `publish:` is refused, not ignored.
        let e = with("publish: { image: 'web:1', to: 'reg.io/w:1', bye: digest }")
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(e.contains("bye"), "names the unknown key: {e}");
    }

    /// D4 guard 3: «what is live, and from which commit» has to be answerable
    /// FROM THE NODE ALONE. The records have held the answer since the release
    /// store landed and nothing could read them, which is a guard met on paper.
    #[test]
    fn the_releases_a_node_holds_are_readable_newest_first() {
        use delonix_state::release::{ReleaseRecord, ReleaseStore};
        let tmp = tempfile::tempdir().unwrap();
        let store = ReleaseStore::open(tmp.path()).unwrap();
        let rec = |ns: &str, rel: &str, hex: &str, at: u64| ReleaseRecord {
            namespace: ns.into(),
            release: rel.into(),
            digest: format!("sha256:{}", hex.repeat(8)),
            image: format!("registry.internal/apps/{rel}:abc1234"),
            commit: "abc1234def567890".into(),
            pipeline: format!("{ns}/{rel}"),
            run_id: format!("r-{at}"),
            step: "publish".into(),
            source_url: "ssh://git@example.com/apps/r.git".into(),
            source_ref: "refs/heads/main".into(),
            created_unix: at,
        };
        store
            .append(&rec("production", "web", "ab12cd34", 100))
            .unwrap();
        store
            .append(&rec("production", "web", "cd34ef56", 300))
            .unwrap();
        store
            .append(&rec("staging", "api", "ef56ab12", 200))
            .unwrap();

        // Newest first ACROSS releases, not only within one.
        let all = release_rows(&store, None, None);
        assert_eq!(
            all.iter().map(|r| r.created_unix).collect::<Vec<_>>(),
            vec![300, 200, 100],
            "newest first across releases"
        );
        // The provenance the guard asks for is on every row.
        assert_eq!(all[0].commit, "abc1234def567890");
        assert_eq!(all[0].pipeline, "production/web");
        assert_eq!(all[0].source_ref, "refs/heads/main");

        // One release, and one namespace.
        assert_eq!(release_rows(&store, Some("web"), None).len(), 2);
        assert_eq!(release_rows(&store, None, Some("staging")).len(), 1);
        assert_eq!(release_rows(&store, Some("web"), Some("staging")).len(), 0);
        // A name that matches nothing gives NO rows, which is what the command
        // turns into a named refusal: an empty table cannot be told apart from
        // «released nothing yet».
        assert!(release_rows(&store, Some("nope"), None).is_empty());
    }

    /// F5: `observe:` watches what the run PROPOSED to, waits for one state,
    /// and its timeout is refused by the name of its own field.
    #[test]
    fn observe_watches_the_source_the_run_proposes_to() {
        let with = |observe: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: t, image: alpine:3, run: echo ok }}]\n  propose: {{ to: GitOpsSource/production }}\n  observe: {observe}\n"
            ))
        };
        let ok = with("{ gitopsSource: production }").unwrap();
        let obs = ok.observe.as_ref().expect("an observe block");
        assert_eq!(obs.until, "plan-empty", "the default is the only value");
        validate("web", &ok).unwrap();
        validate(
            "web",
            &with("{ gitopsSource: production, timeout: 15m }").unwrap(),
        )
        .unwrap();

        // Watching a source the run does not propose to.
        let e = validate("web", &with("{ gitopsSource: staging }").unwrap())
            .expect_err("a run waits on what it proposed")
            .to_string();
        assert!(e.contains("staging"), "names what is observed: {e}");
        assert!(
            e.contains("GitOpsSource/production"),
            "names what is proposed to: {e}"
        );

        // `until` is a closed set of one.
        let e = validate(
            "web",
            &with("{ gitopsSource: production, until: applied }").unwrap(),
        )
        .expect_err("only plan-empty")
        .to_string();
        assert!(e.contains("applied") && e.contains("plan-empty"), "{e}");

        // The timeout is refused by the name of ITS OWN field, which is the
        // defect this slice fixed: every caller of the shared parser used to be
        // told about `spec.source.interval`.
        let e = validate(
            "web",
            &with("{ gitopsSource: production, timeout: 5s }").unwrap(),
        )
        .expect_err("under the floor")
        .to_string();
        assert!(e.contains("observe.timeout"), "names its own field: {e}");
        assert!(!e.contains("source.interval"), "not another field's: {e}");

        // An unknown key inside `observe:` is refused, not ignored.
        let e = with("{ gitopsSource: production, untl: plan-empty }")
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(e.contains("untl"), "names the unknown key: {e}");
    }

    /// ADR-0143's soak. It lives INSIDE `observe.timeout`, so a soak at least
    /// as long as the window can never elapse there — refused at apply rather
    /// than at a run that would wait out the whole timeout and then report a
    /// plan that was empty the entire time.
    #[test]
    fn a_soak_must_be_shorter_than_the_window_it_lives_in() {
        let with = |observe: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: t, image: alpine:3, run: echo ok }}]\n  propose: {{ to: GitOpsSource/production }}\n  observe: {observe}\n"
            ))
        };

        // Shorter: accepted.
        validate(
            "web",
            &with("{ gitopsSource: production, timeout: 15m, soak: 5m }").unwrap(),
        )
        .expect("a soak inside the window");
        // Absent: accepted, and that is the behaviour before the field.
        validate(
            "web",
            &with("{ gitopsSource: production, timeout: 15m }").unwrap(),
        )
        .unwrap();

        // Equal and longer: both refused, and the sentence names BOTH values,
        // because «the soak must be shorter» without them makes the author go
        // looking for the other one.
        for (soak, timeout) in [("15m", "15m"), ("20m", "15m")] {
            let e = validate(
                "web",
                &with(&format!(
                    "{{ gitopsSource: production, timeout: {timeout}, soak: {soak} }}"
                ))
                .unwrap(),
            )
            .expect_err("a soak that cannot elapse")
            .to_string();
            assert!(e.contains(soak) && e.contains(timeout), "{e}");
            assert!(e.contains("must be shorter"), "{e}");
        }

        // Against the DEFAULT window, not against «no timeout at all»: the
        // default is 15m, so a 20m soak is refused with nothing written.
        let e = validate(
            "web",
            &with("{ gitopsSource: production, soak: 20m }").unwrap(),
        )
        .expect_err("a soak longer than the default window")
        .to_string();
        assert!(
            e.contains(OBSERVE_DEFAULT_TIMEOUT),
            "names the default: {e}"
        );

        // And it is refused by the name of its own field.
        let e = validate(
            "web",
            &with("{ gitopsSource: production, soak: 5s }").unwrap(),
        )
        .expect_err("under the floor")
        .to_string();
        assert!(e.contains("observe.soak"), "names its own field: {e}");
    }

    /// D4: `release:` records the digest a publish reports, so it is refused
    /// anywhere there is no digest to record.
    #[test]
    fn a_release_needs_a_publish_step() {
        let with = |step: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: p, {step} }}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
            .unwrap()
        };
        let ok = with("publish: { image: 'web:1', to: 'reg.io/apps/web:1' }, release: web");
        assert_eq!(ok.steps[0].release.as_deref(), Some("web"));
        validate("web", &ok).unwrap();

        // A release beside anything that reports no digest.
        for step in [
            "image: alpine:3, run: echo ok",
            "scan: { image: 'web:1' }",
            "admit: { image: 'web:1', against: RuntimePolicy/p }",
        ] {
            let e = validate("web", &with(&format!("{step}, release: web")))
                .expect_err("nothing there reports a digest")
                .to_string();
            assert!(e.contains("publish"), "names what is missing: {e}");
            assert!(e.contains("web"), "names the release: {e}");
        }

        // The name becomes a path component of the record.
        for bad in ["../escape", "Web", "-web", "web-", ""] {
            let e = validate(
                "web",
                &with(&format!(
                    "publish: {{ image: 'web:1', to: 'reg.io/apps/web:1' }}, release: '{bad}'"
                )),
            )
            .expect_err("not a name")
            .to_string();
            assert!(e.contains("is not a name"), "for {bad:?}: {e}");
        }
    }

    /// A target with no reference is resolved to `latest` by `parse_reference`
    /// (measured), so publishing `registry/repo` would put every run of every
    /// commit behind one moving tag — the thing D4 spends three guards
    /// avoiding. It is refused, and the refusal shows the reference to write.
    #[test]
    fn a_publish_target_without_a_reference_is_refused() {
        let with = |to: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: p, publish: {{ image: 'web:1', to: '{to}' }} }}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
            .unwrap()
        };
        let e = validate("web", &with("registry.internal/apps/web"))
            .expect_err("a bare repository publishes ':latest'")
            .to_string();
        assert!(e.contains("latest"), "names what it would publish as: {e}");
        assert!(
            e.contains("registry.internal/apps/web:${commit}"),
            "shows the reference to write: {e}"
        );

        // A tag is a reference; so is a digest. Both pass.
        validate("web", &with("registry.internal/apps/web:1.2.3")).unwrap();
        validate("web", &with("registry.internal/apps/web@sha256:aa")).unwrap();
        // The `:` has to be in the LAST path component: a port on the host is
        // not a reference.
        let e = validate("web", &with("registry.internal:5000/apps/web"))
            .expect_err("a host port is not a reference")
            .to_string();
        assert!(e.contains("latest"), "{e}");
    }

    /// `${digest}` is in the ADR's example beside `produces:`, and neither is
    /// built — both belong to `publish by digest`. Left alone, an
    /// unsubstituted `${digest}` reaches the image resolver as a literal and
    /// returns «no such image», which sends the author to look at a registry
    /// when the answer is that the feature has not arrived.
    #[test]
    fn an_unsubstituted_placeholder_is_refused_by_name() {
        let with = |step: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: b, {step} }}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
            .unwrap()
        };
        for (step, field) in [
            // A TAG is text, and `web:${digest}` is not the artefact-reference
            // shape, so it stays a placeholder the engine does not substitute.
            (
                "image: { build: { tag: 'web:${digest}' } }",
                "image.build.tag",
            ),
            // A bare `${digest}` names no artefact: the name half is empty.
            ("scan: { image: '${digest}' }", "scan.image"),
            (
                "admit: { image: '${digest}', against: RuntimePolicy/p }",
                "admit.image",
            ),
            ("image: '${digest}', run: echo ok", "image"),
            // `publish.to` is a REGISTRY reference and is never exempt: an
            // artefact name says nothing about where it should be pushed.
            (
                "publish: { image: web, to: 'reg/web@${digest}' }",
                "publish.to",
            ),
        ] {
            let e = validate("web", &with(step))
                .expect_err(&format!("{field} has to refuse ${{digest}}"))
                .to_string();
            assert!(e.contains("${digest}"), "names the placeholder: {e}");
            assert!(e.contains(field), "names the field: {e}");
            assert!(e.contains("${commit}"), "names the ones it does know: {e}");
        }
        // The one it DOES substitute passes, everywhere.
        validate("web", &with("image: { build: { tag: 'web:${commit}' } }")).unwrap();
    }

    /// A build's paths are resolved inside the run's workspace. An absolute
    /// context, or one climbing out with `..`, would build from something the
    /// checked-out source does not contain — a supply-chain hole dressed as a
    /// convenience.
    #[test]
    fn a_build_cannot_reach_outside_the_workspace() {
        let with = |field: &str, v: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: b, image: {{ build: {{ tag: 'w:1', {field}: '{v}' }} }} }}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
            .unwrap()
        };
        for field in ["context", "file"] {
            for bad in ["/etc", "../out", "a/../../out"] {
                let e = validate("web", &with(field, bad))
                    .expect_err(&format!("{field} '{bad}' has to be refused"))
                    .to_string();
                assert!(e.contains(bad), "names the path: {e}");
                assert!(e.contains(field), "names the field: {e}");
            }
            // A relative path inside the workspace is the point of the field.
            validate("web", &with(field, "app")).unwrap();
        }
    }

    /// F4b: «the REAL admission, before any apply». The step is judged by the
    /// node's own `gate::decide`, which is the point `delonix-node-api` and
    /// `delonix-cri` already share — a pipeline that said «admitted» from its
    /// own copy of the rules and was then refused at apply would be a green
    /// run that lied.
    #[test]
    fn an_admit_step_is_judged_by_the_node_and_takes_only_what_it_reads() {
        let with = |step: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: a, {step} }}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
        };
        // The shape the ADR writes.
        let ok =
            with("admit: { image: 'web@sha256:aa', against: RuntimePolicy/production }").unwrap();
        validate("web", &ok).unwrap();
        let a = ok.steps[0].admit.as_ref().unwrap();
        assert_eq!(a.image, "web@sha256:aa");
        assert_eq!(a.against, "RuntimePolicy/production");

        // `against` names the KIND, and the Kind is enforced even though the
        // name after it selects nothing: `RuntimePolicy` is a node-wide
        // singleton and `SecurityPolicy` has no name field, so a step saying
        // `NetworkPolicy/x` expected a judgement this does not make.
        for bad in ["NetworkPolicy/x", "RuntimePolicy", "production", ""] {
            let s = with(&format!(
                "admit: {{ image: 'web@sha256:aa', against: '{bad}' }}"
            ))
            .unwrap();
            let e = validate("web", &s)
                .expect_err(&format!("against '{bad}' has to be refused"))
                .to_string();
            assert!(e.contains("RuntimePolicy"), "names what it must be: {e}");
        }

        // An admit step runs nothing, so what only a running step reads is
        // refused by name rather than ignored — the same rule `scan` carries.
        for (field, extra) in [
            ("image", "image: alpine"),
            ("run", "run: echo ok"),
            ("cache", "cache: ['/x']"),
            ("secretFiles", "secretFiles: ['t']"),
        ] {
            let s = with(&format!(
                "admit: {{ image: 'web@sha256:aa', against: RuntimePolicy/p }}, {extra}"
            ))
            .unwrap();
            let e = validate("web", &s)
                .expect_err(&format!("'{field}' beside admit has to be refused"))
                .to_string();
            assert!(e.contains(field), "names the field to drop: {e}");
        }

        // A step is one or the other: both would have two verdicts and one
        // record to report them in.
        let both = with(
            "admit: { image: 'web@sha256:aa', against: RuntimePolicy/p }, scan: { image: 'web@sha256:aa' }",
        )
        .unwrap();
        let e = validate("web", &both).unwrap_err().to_string();
        assert!(e.contains("not both"), "says they are exclusive: {e}");

        // D8 reaches it like every other step: a tag in `attached` is refused.
        let tagged = spec_of_yaml(
            "  mode: attached\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: a, admit: { image: 'web:1', against: RuntimePolicy/p } }]\n  propose: { to: GitOpsSource/production }\n  forge: { kind: github, statusRef: Secret/f }\n",
        )
        .unwrap();
        let e = validate("web", &tagged).unwrap_err().to_string();
        assert!(e.contains("digest"), "D8 reaches an admit step too: {e}");
    }

    /// An unknown key inside `admit:` is refused rather than ignored, like
    /// every other block here — an author who wrote `agains:` believed they
    /// had named the policy.
    #[test]
    fn an_unknown_key_inside_admit_is_refused() {
        let e = spec_of_yaml(
            "  mode: native\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: a, admit: { image: 'x', agains: RuntimePolicy/p } }]\n  propose: { to: GitOpsSource/production }\n",
        )
        .map(|_| ())
        .unwrap_err()
        .to_string();
        assert!(e.contains("agains"), "names the unknown key: {e}");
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
    /// F3: what a timer would fail on at EVERY fire is refused once, at
    /// apply. Each of these applied green before F3 and then failed the run —
    /// measured with `path: .` (the example's own value, DX-1601 every 15 s)
    /// and `to: web`.
    #[test]
    fn what_would_fail_every_fire_is_refused_at_apply() {
        let with = |source: &str, to: &str| {
            spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main{source} }}\n  steps: [{{ name: t, image: alpine, run: echo ok }}]\n  propose: {{ to: {to} }}\n"
            ))
            .unwrap()
        };
        assert!(validate("web", &with("", "GitOpsSource/web")).is_ok());
        assert!(validate("web", &with(", path: app", "GitOpsSource/web")).is_ok());
        for (source, to, why) in [
            (", path: .", "GitOpsSource/web", "path: ."),
            (
                ", interval: 5s",
                "GitOpsSource/web",
                "an interval under 15s",
            ),
            ("", "web", "a bare name in propose.to"),
            ("", "Secret/web", "another Kind in propose.to"),
            ("", "GitOpsSource/", "no name in propose.to"),
        ] {
            assert!(
                validate("web", &with(source, to)).is_err(),
                "{why} must be refused"
            );
        }
    }

    /// F4a: a scan step runs nothing, so what only a running step reads is
    /// refused by name, and its threshold is one the scanner knows.
    #[test]
    fn a_scan_step_takes_only_what_a_scan_reads() {
        let with = |mode: &str, step: &str| {
            spec_of_yaml(&format!(
                "  mode: {mode}\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: s, {step} }}]\n  propose: {{ to: GitOpsSource/web }}\n"
            ))
            .unwrap()
        };
        let ok = with("native", "scan: { image: 'alpine:3.20' }");
        assert!(validate("web", &ok).is_ok());
        assert_eq!(
            ok.steps[0].scan.as_ref().unwrap().fail_on,
            "high",
            "D6: high when not written"
        );
        assert!(validate(
            "web",
            &with("native", "scan: { image: 'alpine:3.20', failOn: critical }")
        )
        .is_ok());
        for (mode, step, why) in [
            ("native", "scan: { image: a }, run: echo", "run beside scan"),
            (
                "native",
                "scan: { image: a }, image: b",
                "image beside scan",
            ),
            (
                "native",
                "scan: { image: a }, cache: [t/]",
                "cache beside scan",
            ),
            (
                "native",
                "scan: { image: a }, secretFiles: [k]",
                "secretFiles beside scan",
            ),
            (
                "native",
                "scan: { image: a, failOn: severe }",
                "a severity the scanner does not know",
            ),
            (
                "attached",
                "scan: { image: 'a:1' }",
                "a tag in attached (D8)",
            ),
        ] {
            assert!(
                validate("web", &with(mode, step)).is_err(),
                "{why} must be refused"
            );
        }
        assert!(
            spec_of_yaml(
                "  mode: native\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: s, scan: { image: a, admit: x } }]\n  propose: { to: GitOpsSource/web }\n"
            )
            .is_err(),
            "an unknown key inside scan is refused by the parser"
        );
    }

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

    /// D4: the pair is the whole set. The defect this closes is NOT a bad
    /// error message — it is that `as: comit` used to PARSE, reach a record,
    /// and read back as a proposal nobody can resolve, while the author
    /// believed they had opted into a commit.
    #[test]
    fn propose_as_outside_the_pair_is_refused_by_name() {
        for bad in ["comit", "releases", "tag", "Release", ""] {
            let s = spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: t, run: echo ok }}]\n  propose: {{ to: GitOpsSource/production, as: '{bad}' }}\n"
            ))
            .unwrap();
            let e = validate("web", &s)
                .expect_err(&format!("propose.as '{bad}' has to be refused, not stored"))
                .to_string();
            // The message has to carry the REFUSED value: a sentence that only
            // lists the two good names leaves the author hunting for which of
            // their fields was wrong.
            assert!(e.contains(bad), "names the refused value '{bad}': {e}");
            assert!(e.contains("release") && e.contains("commit"), "{e}");
        }
        // And the two good names still pass, or the check is a wall.
        for good in PROPOSE_AS_CHOICES {
            let s = spec_of_yaml(&format!(
                "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: t, run: echo ok }}]\n  propose: {{ to: GitOpsSource/production, as: {good} }}\n"
            ))
            .unwrap();
            validate("web", &s).unwrap_or_else(|e| panic!("'{good}' is a D4 name: {e}"));
        }
    }

    /// The forge's name is closed for the same reason, one phase earlier than
    /// it is read: `forge` is PARSED and STORED today and consumed by F6, so an
    /// unknown name stored now is a pipeline that silently writes its status
    /// nowhere the day F6 lands.
    #[test]
    fn an_unknown_forge_kind_is_refused_rather_than_stored() {
        let s = spec_of_yaml(
            "  mode: attached\n  source: { url: 'file:///r', ref: refs/heads/main }\n  steps: [{ name: t, image: 'alpine@sha256:aa', run: echo ok }]\n  propose: { to: GitOpsSource/production }\n  forge: { kind: githb, statusRef: Secret/forge }\n",
        )
        .unwrap();
        let e = validate("web", &s).unwrap_err().to_string();
        assert!(e.contains("githb"), "names the refused forge: {e}");
        assert!(e.contains("github") && e.contains("gitlab"), "{e}");
    }

    /// The published schema and the code answer the same question, so an editor
    /// validating the manifest does not call a typo fine and leave the engine
    /// to be the only one that noticed.
    #[test]
    fn the_published_schema_offers_the_same_propose_as_values_as_the_code() {
        let schema = serde_json::to_value(schemars::schema_for!(PipelineSpec)).unwrap();
        // `propose` is published by reference, so the enum lives under the
        // definition, not under `properties` of the spec.
        let from_schema = schema["$defs"]["ProposeSpec"]["properties"]["as"]["enum"]
            .as_array()
            .expect("propose.as has to carry an enum, or an editor validates a typo as fine")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(from_schema, PROPOSE_AS_CHOICES.to_vec());
    }

    /// D4: `propose.as` defaults to `release`, and the dry-run shows it, so
    /// nobody has to read this ADR to find out what an absent field did.
    #[test]
    fn propose_as_defaults_to_release_and_the_dry_run_shows_it() {
        let d = doc(&format!("{BASE}  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{{ name: t, run: echo ok }}]\n  propose: {{ to: GitOpsSource/production }}\n"));
        let out = serde_yaml::to_string(&spec_with_defaults(&d).unwrap()).unwrap();
        assert!(out.contains("release"), "{out}");
    }

    // --- `produces:` with `${digest}` (ADR-0137 F4b) ------------------------

    fn steps_of(steps: &str) -> Result<PipelineSpec> {
        spec_of_yaml(&format!(
            "  mode: native\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: {steps}\n  propose: {{ to: GitOpsSource/production }}\n"
        ))
    }

    /// `docker://` is the line between a step type and a workflow engine. The
    /// scheme names an OCI image this engine already runs; everything else
    /// names something it refuses by name.
    #[test]
    fn a_container_action_is_the_reference_behind_the_scheme() {
        assert_eq!(
            container_action("docker://ghcr.io/org/linter@sha256:ab"),
            Some("ghcr.io/org/linter@sha256:ab")
        );
        assert_eq!(container_action("docker://alpine:3"), Some("alpine:3"));
        for not in [
            "docker://",
            "actions/checkout@v4",
            "./.github/actions/x",
            "",
        ] {
            assert_eq!(container_action(not), None, "{not}");
        }
    }

    /// `@actions/core`'s `getInput` is `INPUT_${name.replace(/ /g, '_')
    /// .toUpperCase()}`: a SPACE becomes an underscore and a HYPHEN does not.
    /// Matching it is the point — `getInput('my-input')` reads
    /// `INPUT_MY-INPUT`, and an action whose input silently did not arrive is
    /// worse than one that was refused.
    #[test]
    fn an_input_reaches_the_action_under_the_name_the_toolkit_computes() {
        assert_eq!(input_var("path"), "INPUT_PATH");
        assert_eq!(input_var("my-input"), "INPUT_MY-INPUT");
        assert_eq!(input_var("two words"), "INPUT_TWO_WORDS");
        assert_eq!(input_var("MiXeD"), "INPUT_MIXED");
    }

    /// `uses:` that is not a container action is refused BY NAME, with the one
    /// form this engine runs — the refusal list is the product (ADR-0137 F7).
    #[test]
    fn a_javascript_action_is_refused_by_name() {
        for uses in [
            "actions/checkout@v4",
            "./.github/actions/build",
            "docker://",
        ] {
            let e = steps_of(&format!("[{{ name: a, uses: '{uses}' }}]"))
                .and_then(|s| validate("web", &s))
                .expect_err(uses)
                .to_string();
            assert!(e.contains("not a container action"), "{uses}: {e}");
            assert!(e.contains("docker://"), "names the form it runs: {e}");
            assert!(e.contains(uses), "names what was written: {e}");
        }
    }

    /// A container action IS its image and runs its own entrypoint, so a field
    /// that says otherwise is refused: an author who wrote `run:` beside
    /// `uses:` believed their command would replace it.
    #[test]
    fn a_field_that_contradicts_the_action_is_refused_by_name() {
        let action = "uses: 'docker://alpine:3'";
        for (field, extra) in [
            ("run", "run: make"),
            ("image", "image: alpine:3"),
            ("scan", "scan: { image: 'web:1' }"),
            (
                "publish",
                "publish: { image: 'web:1', to: 'r/w:1', by: digest }",
            ),
        ] {
            let e = steps_of(&format!("[{{ name: a, {action}, {extra} }}]"))
                .and_then(|s| validate("web", &s))
                .expect_err(field)
                .to_string();
            assert!(e.contains("runs its own entrypoint"), "{field}: {e}");
            assert!(e.contains(field), "names the field: {e}");
        }
    }

    /// `with:` is the inputs of an action. On a step with no `uses:` it reaches
    /// something that reads none, so it is refused rather than ignored.
    #[test]
    fn inputs_without_an_action_are_refused_by_name() {
        let e = steps_of("[{ name: a, image: alpine:3, run: make, with: { path: . } }]")
            .and_then(|s| validate("web", &s))
            .expect_err("with without uses")
            .to_string();
        assert!(e.contains("has no uses:"), "{e}");
    }

    /// D8 reaches the action's reference like any other: with the scheme off,
    /// what is left is an image this node has to resolve.
    #[test]
    fn an_attached_action_needs_a_digest_like_every_other_reference() {
        let attached = |step: &str| {
            spec_of_yaml(&format!(
                "  mode: attached\n  source: {{ url: 'file:///r', ref: refs/heads/main }}\n  steps: [{step}]\n  propose: {{ to: GitOpsSource/production }}\n"
            ))
            .and_then(|s| validate("web", &s))
        };
        let e = attached("{ name: a, uses: 'docker://ghcr.io/org/linter:v1' }")
            .expect_err("a tag in attached")
            .to_string();
        assert!(e.contains("requires an image digest"), "{e}");
        assert!(
            e.contains("ghcr.io/org/linter:v1"),
            "without the scheme: {e}"
        );
        assert!(
            attached("{ name: a, uses: 'docker://ghcr.io/org/linter@sha256:abc' }").is_ok(),
            "a digest is accepted"
        );
    }

    /// The form of `produces:` and of a reference to it. `<name>@${digest}` is
    /// a REFERENCE the engine resolves, not a string template — the whole text
    /// has to be the token, and `${digest}` is the only suffix that makes one.
    #[test]
    fn an_artefact_reference_is_the_whole_token_and_nothing_else() {
        assert_eq!(produced_artefact("web@${digest}"), Some("web"));
        assert_eq!(
            produced_artefact("registry.internal/apps/web@${digest}"),
            Some("registry.internal/apps/web")
        );
        // Not the token: a name half that is empty, a suffix that is only part
        // of the text, a tag rather than a digest, and a real digest.
        for not in [
            "${digest}",
            "web@${digest}:1",
            "web:${digest}",
            "web@sha256:ab",
            "web",
            "",
        ] {
            assert_eq!(produced_artefact(not), None, "{not:?}");
        }
        // A space is not trimmed away: a reference with one would not resolve,
        // and accepting it silently would hide the typo.
        assert_eq!(produced_artefact("web @${digest}"), Some("web "));
        assert!(!valid_artefact_name("web "));
        assert!(valid_artefact_name("registry.internal/apps/web-1_2"));
        for bad in ["Web", "web:1", "web@x", "-web", "web/", "a//b", ".web"] {
            assert!(!valid_artefact_name(bad), "{bad}");
        }
    }

    /// Only a build makes a digest, so only a build may declare an artefact.
    #[test]
    fn only_a_build_may_produce_an_artefact() {
        steps_of(
            "[{ name: b, image: { build: { tag: 'web:${commit}' } }, produces: 'web@${digest}' }]",
        )
        .and_then(|s| validate("web", &s))
        .expect("a build may produce");

        for step in [
            "{ name: b, image: 'alpine:3', run: echo ok, produces: 'web@${digest}' }",
            "{ name: b, scan: { image: 'alpine:3' }, produces: 'web@${digest}' }",
            "{ name: b, run: echo ok, produces: 'web@${digest}' }",
        ] {
            let e = steps_of(&format!("[{step}]"))
                .and_then(|s| validate("web", &s))
                .expect_err(step)
                .to_string();
            assert!(e.contains("does not build an image"), "{e}");
        }
    }

    /// A malformed `produces:` is refused BY NAME, with the form it should
    /// have — not left to fail as an image lookup later.
    #[test]
    fn a_malformed_produces_is_refused_by_name() {
        let build = "image: { build: { tag: 'web:${commit}' } }";
        for (produces, needle) in [
            ("web", "it must be written"),
            ("web@sha256:ab", "it must be written"),
            ("${digest}", "it must be written"),
            ("Web@${digest}", "not a name an image can be pushed under"),
            ("web:1@${digest}", "not a name an image can be pushed under"),
        ] {
            let e = steps_of(&format!("[{{ name: b, {build}, produces: '{produces}' }}]"))
                .and_then(|s| validate("web", &s))
                .expect_err(produces)
                .to_string();
            assert!(e.contains(needle), "{produces}: {e}");
            // The subject is named either whole (a form the engine cannot read)
            // or by its artefact half (a name it read and refuses), and never
            // by neither: an author scanning for what they typed finds it.
            let artefact = produced_artefact(produces).unwrap_or(produces);
            assert!(e.contains(artefact), "names the subject: {e}");
        }
    }

    /// Two steps producing one name leaves a later step unable to say which it
    /// meant, so the pipeline is refused rather than one of them winning.
    #[test]
    fn two_steps_may_not_produce_the_same_artefact() {
        let build = "image: { build: { tag: 'web:${commit}' } }";
        let e = steps_of(&format!(
            "[{{ name: a, {build}, produces: 'web@${{digest}}' }}, {{ name: b, {build}, produces: 'web@${{digest}}' }}]"
        ))
        .and_then(|s| validate("web", &s))
        .expect_err("two producers of one name")
        .to_string();
        assert!(e.contains("both produce 'web'"), "{e}");
        assert!(e.contains("'a'") && e.contains("'b'"), "names both: {e}");
    }

    /// A reference is only honest if the producing step has already run, and
    /// `needs` is the only thing that orders steps. Three refusals: an artefact
    /// nobody produces, a step referring to its own, and one that does not need
    /// its producer.
    #[test]
    fn a_reference_must_name_a_producer_this_step_needs() {
        let build = "image: { build: { tag: 'web:${commit}' } }";
        let produces = "produces: 'web@${digest}'";

        // The whole chain, as the ADR writes it.
        steps_of(&format!(
            "[{{ name: build, {build}, {produces} }}, {{ name: scan, needs: [build], scan: {{ image: 'web@${{digest}}' }} }}, {{ name: admit, needs: [scan], admit: {{ image: 'web@${{digest}}', against: RuntimePolicy/p }} }}, {{ name: publish, needs: [admit], publish: {{ image: 'web@${{digest}}', to: 'reg/web:${{commit}}' }} }}]"
        ))
        .and_then(|s| validate("web", &s))
        .expect("the ADR's own chain");

        // Declared LATER in the document, but needed: the list's order is not
        // the run's order.
        steps_of(&format!(
            "[{{ name: scan, needs: [build], scan: {{ image: 'web@${{digest}}' }} }}, {{ name: build, {build}, {produces} }}]"
        ))
        .and_then(|s| validate("web", &s))
        .expect("declared later, still needed");

        let e = steps_of("[{ name: s, scan: { image: 'web@${digest}' } }]")
            .and_then(|s| validate("web", &s))
            .expect_err("nobody produces it")
            .to_string();
        assert!(e.contains("which no step of this pipeline produces"), "{e}");
        assert!(e.contains("produces: web@${digest}"), "says how: {e}");

        let e = steps_of(&format!(
            "[{{ name: b, {build}, {produces}, run: 'echo ok' }}, {{ name: s, needs: [b], scan: {{ image: 'web@${{digest}}' }} }}]"
        ))
        .and_then(|s| validate("web", &s));
        assert!(e.is_ok(), "a build may run what it built: {e:?}");

        // A step CANNOT refer to its own artefact, and there is no check for it
        // because the shape cannot be written: `produces:` needs a build, and a
        // build is already refused beside each of the four fields a reference
        // could appear in. Proved here, so the absence of that check stays
        // justified if those rules ever move.
        for (beside, needle) in [
            (
                "publish: { image: 'web@${digest}', to: 'reg/web:${commit}' }",
                "a publish step runs nothing",
            ),
            ("scan: { image: 'web@${digest}' }", "scan"),
            (
                "admit: { image: 'web@${digest}', against: RuntimePolicy/p }",
                "admit",
            ),
        ] {
            let e = steps_of(&format!("[{{ name: b, {build}, {produces}, {beside} }}]"))
                .and_then(|s| validate("web", &s))
                .expect_err(beside)
                .to_string();
            assert!(e.contains(needle), "{beside}: {e}");
        }

        // Produced, but nothing orders the two.
        let e = steps_of(&format!(
            "[{{ name: b, {build}, {produces} }}, {{ name: s, scan: {{ image: 'web@${{digest}}' }} }}]"
        ))
        .and_then(|s| validate("web", &s))
        .expect_err("no needs")
        .to_string();
        assert!(e.contains("which this step does not need"), "{e}");
        assert!(e.contains("'b'"), "names the producer: {e}");
    }

    /// `reaches` walks `needs` transitively and terminates on a cycle, which a
    /// manifest may perfectly well contain while it runs — `first_cycle`
    /// reports that separately, and this must not hang before it gets there.
    #[test]
    fn reaches_is_transitive_and_survives_a_cycle() {
        let three = steps_of(
            "[{ name: a, run: echo a }, { name: b, needs: [a], run: echo b }, { name: c, needs: [b], run: echo c }]",
        )
        .unwrap();
        assert!(reaches(&three.steps, "c", "a"), "transitively");
        assert!(!reaches(&three.steps, "a", "c"), "and not backwards");
        assert!(
            !reaches(&three.steps, "a", "a"),
            "a step does not need itself"
        );

        let loopy = steps_of(
            "[{ name: a, needs: [b], run: echo a }, { name: b, needs: [a], run: echo b }]",
        )
        .unwrap();
        assert!(reaches(&loopy.steps, "a", "b"));
        assert!(!reaches(&loopy.steps, "a", "zzz"), "terminates on a cycle");
    }
}
