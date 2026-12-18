//! What each Kind IS — one table, instead of six lists that have to agree.
//!
//! Every column here already existed, each as a separate constant living beside
//! the code that consumed it: `KINDS` (the apply order), `CONVERGING_KINDS`,
//! `TEARDOWN_KINDS`, `kind_honors_namespace`, the `DECLARATIVOS` of the wait
//! test, and the arms of `presence()`. Nothing tied them together, and they
//! drifted — with measured symptoms, all of the same shape: a Kind answered one
//! list and not the others, and the gap was invisible because the wrong answer
//! still looked like a working command.
//!
//! - `Vm`/`FirewallPolicy`/`ShareVolume` got a reconciler adapter and stayed OUT
//!   of `CONVERGING_KINDS`, so `converge_and_stamp` skipped them — hidden
//!   because the old per-Kind apply is idempotent and converged by the wrong path.
//! - `NetworkRoute` entered `KINDS` and was applied for versions with no arm in
//!   `presence()`, so `ls`/`describe` called a resource the apply creates an
//!   «unsupported kind».
//! - The declarative Kinds never say `"yes"`, and `stack wait` read that as
//!   «absent», burning the whole `--timeout` on a stack that was entirely up.
//!
//! So the lists are now DERIVED from this table and the table is the only place
//! a Kind is described. Adding one without answering every column does not
//! compile; answering a column wrong is what the tests at the bottom are for.
//!
//! What is deliberately NOT here: `Desired.ownable`. It is decided inside each
//! Kind's `desired()`, which needs a document to run, so a copy in this table
//! would be a seventh list with nothing forcing it to agree with the real
//! value — the exact arrangement this module exists to remove.

/// The name of each Kind, in the one place a rename has to touch.
///
/// # Why these exist
///
/// Measured while renaming `Tunnel`→`Gateway`: the name of a Kind was a bare
/// string literal repeated **106 times across ten files**, plus a second
/// hand-kept list of them in `schema.rs`. Renaming one meant a careful sweep
/// with nothing to catch a site that was missed — and a missed site does not
/// fail loudly, it makes one code path stop recognising a Kind the rest of the
/// engine still serves.
///
/// That is the same defect this module already removed for the FACTS about a
/// Kind — six lists that had to agree and drifted — left standing for the NAME.
///
/// # Safe as `match` patterns
///
/// A `&'static str` const is a legal pattern, and a mistyped one degrades to a
/// catch-all BINDING rather than an error. That footgun is closed here by the
/// build itself: the binding makes every later arm unreachable, and this repo
/// runs with `-D warnings`. Verified with a throwaway program before adopting
/// the idiom, not assumed.
///
/// # What a rename now costs
///
/// One line here, one alias arm in `manifest::canonical_kind`, and one row in
/// the test that keeps old spellings loading. Not a sweep.
pub const SECRET: &str = "Secret";
/// The node's own admission ceiling (`<root>/policy.json`), given a manifest
/// form (M04 of `docs/roadmap/13-improvements-traceability.md`). Converges
/// like any other Kind — `stack apply` can raise or tighten it — but its
/// teardown is refused (see [`FACTS`]'s row and `no_teardown_reason` in
/// `cmd/stack.rs`): the ONLY way it comes down is `delonix policy unset`,
/// never a `stack destroy`/`--prune` that simply stopped declaring it.
pub const RUNTIME_POLICY: &str = "RuntimePolicy";
pub const NETWORK: &str = "Network";
pub const NETWORK_ROUTE: &str = "NetworkRoute";
pub const NETWORK_ZONE: &str = "NetworkZone";
/// The use of a storage pool the administrator declared (ADR-0067). A node
/// resource: it names a pool of the allowlist, never a device or a path.
pub const STORAGE_POOL: &str = "StoragePool";
pub const VOLUME: &str = "Volume";
/// An S3-compatible object store (ADR-0081): either provisioned on the node's
/// Ceph Object Gateway, or a reference to a foreign S3 store.
///
/// Renamed to **`Bucket`** by the catalog v1 (ADR-0086 D3; the remeasurement's
/// `ObjectStorage → Bucket` conversion). The identifier stays `OBJECT_STORAGE`
/// on purpose: a rename here is "one line + one alias arm + one test row, not a
/// sweep" (see the module header), so the dozens of `k::OBJECT_STORAGE` call
/// sites and the `objectstorage` module keep their handle while the *spelling a
/// user writes* becomes `Bucket`. `ObjectStorage` keeps loading as a silent
/// alias (`KIND_ALIASES`).
pub const OBJECT_STORAGE: &str = "Bucket";
pub const IMAGE: &str = "Image";
pub const APP: &str = "App";
pub const VM: &str = "VirtualMachine";
/// A system container on a remote provider: a whole userland with VM-like
/// semantics, not a `Container` (ADR-0058).
pub const SYSTEM_CONTAINER: &str = "SystemContainer";
pub const CONTAINER: &str = "Container";
pub const POD: &str = "Pod";
/// The Kind written for a container service (ADR-0086 D4). Lowers at load into
/// its `replicas` `Pod` INSTANCES — the Pod is the instance it creates, not a
/// thing written by hand — so it has no apply of its own (see `cmd::application`).
pub const APPLICATION: &str = "Application";
/// A run-to-completion workload (ADR-0086 D3). Lowers to one `Pod` whose
/// `restartPolicy` defaults to `OnFailure` — retried until it succeeds (see
/// `cmd::job`).
pub const JOB: &str = "Job";
pub const INGRESS: &str = "Ingress";
pub const FIREWALL_POLICY: &str = "NetworkPolicy";
pub const NETWORK_ACCESS_RULE: &str = "NetworkAccessRule";
/// The networking edge a `GatewayProvider` realizes (ADR-0051/0059).
///
/// Renamed to **`Router`** by the catalog v1 (ADR-0086 D3; the remeasurement's
/// `NetworkGateway → Router` conversion — `Router` is the catalog's name for
/// the connectivity edge, leaving `Gateway` for the Gateway-API entry point of
/// D4). As with `OBJECT_STORAGE`, the identifier stays `NETWORK_GATEWAY` so the
/// `network_gateway` module and every `k::NETWORK_GATEWAY` call site keep their
/// handle; only the spelling becomes `Router`, and `NetworkGateway` keeps
/// loading as a silent alias (`KIND_ALIASES`).
pub const NETWORK_GATEWAY: &str = "Router";
/// A single address claimed from an `IPPool` (ADR-0086 D3/D4c, ADR-0090), now
/// LIVE: a declarative claim of ONE address, recorded in the IPAM ledger under
/// `IPAddress/<name>` so nothing else leases it. Node-scoped, like the `IPPool`
/// it claims from.
pub const IP_ADDRESS: &str = "IPAddress";
/// A point-in-time copy of a `Volume` or `VirtualMachine` (ADR-0086 D3, D5d),
/// now LIVE: its own apply (`cmd::snapshot`), converging, torn down, read back.
/// The imperative `vm snapshot` stays beside it. What D5d promised and is still
/// MISSING is the policy around the copy — retention and a `Bucket` destination;
/// without retention a daily snapshot fills the pool, so the Kind is live but
/// not yet complete.
pub const SNAPSHOT: &str = "Snapshot";
/// Non-secret configuration data a workload consumes — the ConfigMap-shaped
/// sibling of `Secret` (ADR-0086 D3), now LIVE: its own apply
/// (`cmd::config_kind`), converging per document, read back by `get configs`.
/// It is NOT lowered into `Secret` — that would encrypt data the writer chose to
/// keep in the clear. The CONSUMER side on the Kind the catalog points workloads
/// at is now built: a `kind: Application` (and `Pod`, and `Job`) reads one
/// through `envFrom` with a `configRef` or a `secretRef`, every key arriving as
/// an environment variable, or as files under `/run/config` and `/run/secrets`
/// with `configFiles`/`secretFiles`. Injecting ONE key into ONE variable
/// (`valueFrom.configMapKeyRef`) has no mapping here and is refused by name
/// rather than silently dropped.
pub const CONFIG: &str = "Config";
/// This node, as a resource one can read back AND declare (ADR-0086 D3, D7;
/// ADR-0101 A6). Its capacity is served by `NodeService.GetCapacity`; its
/// placement labels, taints, schedulability (cordon) and overcommit are written
/// by a declarative `kind: Node` apply and by the `node/v1` `SetNode*` RPCs, both
/// over the one shared `delonix-model::node_meta` record. Node-scoped, like the
/// other node resources of D7.
pub const NODE: &str = "Node";
pub const HTTP_ROUTE: &str = "HTTPRoute";
pub const GATEWAY: &str = "Gateway";
pub const SERVICE: &str = "Service";
pub const IPPOOL: &str = "IPPool";
pub const WORKLOAD: &str = "Workload";

/// Where an application is deployed: a cluster, a kubeconfig and a namespace,
/// named by `app deploy -e <name>`.
///
/// NOT called `Deployment`. Kubernetes owns that word, and this engine already
/// accepts a k8s `Deployment` verbatim in `kube play` (it reads the Kind's
/// `spec.template.metadata.labels`), so the same noun would mean two different
/// things in the same CLI.
pub const ENVIRONMENT: &str = "Environment";
pub const DEPENDENCY: &str = "Dependency";
pub const SHARE_VOLUME: &str = "ShareVolume";
pub const STORAGE: &str = "Storage";
pub const STACK: &str = "Stack";
/// A pull source a node reconciles from on a timer (ADR-0021): a git
/// repository, a ref and a path, applied by a short-lived pass — never a
/// resident process.
pub const GITOPS_SOURCE: &str = "GitOpsSource";
/// CI that runs inside the engine (ADR-0137): a source, a graph of steps that
/// each lower to a `kind: Job`, and a proposal to a `GitOpsSource`. It NEVER
/// applies — D1 — so a document with no `propose` is refused at apply time.
pub const PIPELINE: &str = "Pipeline";
/// Where a resource CAN run (ADR-0141): the destinations the operator already
/// authorized, a residency policy, a measured latency budget and an origin to
/// measure it from. It DECIDES and never CREATES — D1(a) — so the record is a
/// recommendation with its evidence, and a document carrying `create:` or
/// `actuate:` is refused by name.
pub const COMPUTE_PLACEMENT: &str = "ComputePlacement";
/// Telemetry from a source to a destination (ADR-0124 D1): one document says
/// what is collected and where it goes, and the engine renders it into the
/// configuration of one OpenTelemetry Collector per node. It is the owner's
/// decision of 2026-12-18 that this is a Kind of its own and not a
/// `telemetry:` block on the four Kinds that carry workloads — one pipeline
/// spans several workloads AND an engine-wide source, which a block bound to a
/// single workload cannot express.
pub const TELEMETRY: &str = "Telemetry";
/// The three Kinds a `Workload` becomes, in the slash spelling `lowers_to`
/// splits on. A `const` and not a literal for the same reason as the names it
/// joins: it stopped being true the moment `Vm` was renamed, and only a test
/// noticed.
pub const WORKLOAD_LOWERS_TO: &str = "Container/Pod/VirtualMachine";

pub const CLUSTER: &str = "KubernetesCluster";

/// The area a Kind acts on. Printed as a column, so the names are short and the
/// three network ones are split: they answer different questions and a single
/// `network` label would hide that `NetworkRoute` opens a PATH while
/// `FirewallPolicy` decides whether traffic is ALLOWED along it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    /// Runs code: containers, pods, VMs.
    Compute,
    /// Holds bytes: volumes and shares.
    Storage,
    /// Whether a path exists between two addresses.
    NetConnectivity,
    /// Whether traffic along an existing path is permitted.
    NetPolicy,
    /// How something outside the node gets in.
    NetExposure,
    /// Content consumed by a workload: images, secrets.
    Artifact,
    /// Composes or drives other Kinds; not a resource of its own.
    Composition,
    /// The node's own ceiling on what may run, checked at admission — before
    /// any of the domains above get a chance to act. Distinct from
    /// `NetPolicy` (which governs traffic already flowing) and from
    /// `Artifact` (which governs what is pulled): this one governs whether a
    /// `container run`/`vm create` is allowed to happen at all.
    Security,
}

impl Domain {
    /// Deliberately NOT translated: these are identifiers a script can grep for,
    /// like the Kind names beside them in the same table. The words that ARE
    /// prose (`primary`/`declarative`/…) go through `po::t` at the point of
    /// printing.
    pub fn label(self) -> &'static str {
        match self {
            Domain::Compute => "compute",
            Domain::Storage => "storage",
            Domain::NetConnectivity => "net-conn",
            Domain::NetPolicy => "net-policy",
            Domain::NetExposure => "net-exposure",
            Domain::Artifact => "artifact",
            Domain::Composition => "composition",
            Domain::Security => "security",
        }
    }
}

/// What a document of this Kind becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// Has its own apply and survives the `load`.
    Primary,
    /// Rewritten into another Kind at load time as a convenience, not because it
    /// is going away.
    Sugar(&'static str),
    /// Expands into the documents it contains.
    Aggregate,
    /// A foreign schema this engine accepts verbatim, compiled onto another
    /// Kind's mechanism. It DOES survive the load — that is what separates it
    /// from [`Form::Sugar`], which is rewritten into its target and disappears.
    Compat(&'static str),
    /// Still primary — own apply, survives the load — but a successor is
    /// announced and this spelling is on its way out.
    ///
    /// The engine once had a `Deprecated` variant beside this one — REWRITTEN
    /// at load, so the writer got the successor's behaviour for free. It was
    /// removed with the last three Kinds that used it, because a variant with
    /// no constructor is dead weight and `-D warnings` says so. Bring it back
    /// when a Kind needs rewriting rather than announcing: the distinction is
    /// real, and the reason a `Sunset` Kind is NOT rewritten is that rewriting
    /// it would change what the engine DOES.
    ///
    /// `Container` is the case that forced this variant. Lowering it to a
    /// one-container `Pod` looks like a rename and is not: a Pod always builds
    /// a shared netns and its members join it through the `--pod` re-exec, so
    /// every declarative container would silently change its runtime shape —
    /// an extra netns holder each, and a different network path. The name half
    /// was solvable (`pod.rs` honours a member's own name), the netns half is
    /// not. So it is announced, not rewritten, and a future major removes it
    /// once manifests have moved.
    Sunset(&'static str),
    // There is deliberately no `Reserved` variant beside these. It existed, for
    // a Kind «declared in the catalog with no apply of its own yet» (ADR-0086
    // D3): `IPAddress`, `Snapshot`, `Config` and `Node` were born under it. All
    // four are LIVE now — each has an apply, converges, tears down and is read
    // back — so the last row carrying it was rewritten and the variant was left
    // with no constructor, exactly the state the `Deprecated` variant above was
    // removed for. It is gone for the same reason, and `untyped_hint` lost the
    // branch that explained it, which no Kind could reach any more. Bring it
    // back the day a Kind is declared ahead of its apply again: the distinction
    // is real, and the reason it is NOT `Sunset` is that a Reserved Kind has no
    // apply to be on its way out of.
}

impl Form {
    /// The Kind this one hands over to, whether by lowering or by announcement.
    /// Used by the gate that keeps a target from naming a Kind that never
    /// existed.
    pub fn successor(self) -> Option<&'static str> {
        match self {
            Form::Sunset(k) => Some(k),
            other => other.lowers_to(),
        }
    }

    /// The Kind a document of this one ends up as, if it is not itself.
    pub fn lowers_to(self) -> Option<&'static str> {
        match self {
            Form::Sugar(k) | Form::Compat(k) => Some(k),
            // `Sunset` is deliberately not here: it does not lower, it is
            // merely announced. Its successor is checked by the same test,
            // through `successor`.
            Form::Primary | Form::Aggregate | Form::Sunset(_) => None,
        }
    }
}

/// How `stack ls`/`wait` can tell whether the resource is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// A store of its own answers yes/no.
    Registry,
    /// Derived from something else — a Pod is its labelled members.
    Derived,
    /// Nothing to read back: the resource is a directive applied to a target,
    /// not state. `presence()` answers `-`, and **that is not «absent»** — the
    /// distinction `is_pending` exists to make.
    Declarative,
    /// Never reaches `presence()`: it does not survive the load, or is not a
    /// local resource at all.
    NotObservable,
}

/// Whether `metadata.namespace` means anything on a Kind.
///
/// Three states and not a bool, because `Volume` genuinely has three answers:
/// none for a plain volume, real for one with a `share:` block. Modelling that
/// as `true` would make the load stop warning about a namespace that does
/// nothing on every ordinary volume; as `false`, it would warn «namespace has no
/// effect» on a share, whose namespace decides which directory its data lives
/// in — a warning that is not merely useless but wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespaced {
    /// Never — the resource is global to the node.
    Never,
    /// Always.
    Always,
    /// Depends on the document. `honors_namespace` answers `true` so nothing is
    /// warned away wholesale, and the Kind's own apply decides what to do with it.
    PerDocument,
}

/// What a `Replace` of a Kind destroys that **no manifest can rebuild** — the
/// question ADR-0120 D4 makes every Kind answer.
///
/// A column and not a list in `blocked_changes`, deliberately: a Kind added to
/// the table below cannot compile without answering, while a `matches!` on the
/// Kind name is a list nobody is obliged to update. That is exactly how
/// `kind: Node` became create-only by accident (ADR-0115 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceLoss {
    /// A recreate rebuilds the resource from its document, so `--replace all`
    /// authorises it. Measured on the table itself by
    /// `every_kind_with_a_teardown_has_answered_what_it_destroys`: fourteen of
    /// the nineteen Kinds that tear down, plus the sixteen that never do.
    Rebuilt,
    /// EVERY `Replace` of this Kind destroys bytes nobody can rebuild. The text
    /// is the object of «does not authorise destroying …» in the refusal.
    Always(&'static str),
    /// Only when the plan's own reason says this change discards something.
    /// `Snapshot` is here and not in `Always` for a reason that outlives today:
    /// its compared fields are exactly the three target ones, so every
    /// `Replace` IS a re-point now — but if `labels` ever becomes compared,
    /// changing it must stay covered by `all` with no second decision.
    WhenPlanned(&'static str),
}

/// Whether applying the same document twice leaves the same state — the
/// precondition ADR-0134 puts on running a Kind's documents concurrently.
///
/// An enum and not a `bool`, deliberately: `false` would read «shown NOT to be
/// idempotent» when what every row can honestly say today is «nobody measured
/// it». O-F4 is where a Kind earns `Measured`, by the gate that applies the
/// same documents twice and compares the state; the text is that evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Idempotency {
    /// Not measured. The safe answer, and the only one a Kind can give without
    /// a measurement behind it.
    Unproven,
    /// Measured: the same documents applied twice produce the same state. The
    /// text names the measurement (the test or the run), so the claim can be
    /// re-checked rather than believed.
    Measured(&'static str),
}

/// Everything the rest of the code asks about a Kind.
#[derive(Debug, Clone, Copy)]
pub struct KindFacts {
    pub kind: &'static str,
    /// The lowercase plural a caller types (`delonix get pods`). Its own field
    /// and not derived by appending `s`: `Dependency`→`dependencies` and
    /// `Ingress`→`ingresses` do not follow that rule, and a resolver that
    /// guessed would answer «no such resource» for a Kind that is right there.
    pub plural: &'static str,
    /// Accepted abbreviations. Deliberately sparse — a shortname exists when it
    /// is unambiguous AND worth typing; inventing one per Kind only multiplies
    /// the ways two Kinds can collide. Uniqueness across the whole registry is
    /// a TEST, not a convention: a duplicate would silently shadow, which is
    /// the defect class this module exists to have removed.
    pub short: &'static [&'static str],
    /// The `apiVersion` a manifest writes for this Kind.
    ///
    /// A column and not a constant, even though every row says the same thing
    /// today. The CLI restructuring splits it per domain
    /// (`compute.delonix.io/…`, `networking.delonix.io/…`), and a Kind whose
    /// version lives in a shared `const` cannot be moved one at a time — which
    /// is the only way that migration can be reviewed. `delonix.io/v1` also has
    /// to keep LOADING afterwards (ADR-0020, and the promise in
    /// `docs/cli-stability.md`), so the old spelling stays reachable rather
    /// than being renamed away.
    pub api_version: &'static str,
    pub domain: Domain,
    pub form: Form,
    /// Applied by `stack apply`. **The order of the rows below is the order of
    /// the apply**, and `destroy` derives its own by reversing it.
    pub in_stack: bool,
    /// The key of the `kind: Stack` `spec` that groups this Kind, or `""` when
    /// the Kind cannot be grouped (and then [`stack_group_absent_reason`] says
    /// why — a Kind that is silently absent reads as «nobody got round to it»).
    ///
    /// **This column governs the expansion.** `expand_stack`, the schema, the
    /// unknown-field warning and the generated docs all read it, and there is no
    /// second list of groups anywhere. There used to be one: it was written by
    /// hand, and `NetworkRoute`, `NetworkAccessRule`, `Service` and `App` were
    /// applied by `stack apply` and could not be put inside a Stack.
    ///
    /// It is NOT the same question as `in_stack`: a `Dependency` is lowered into
    /// a `NetworkPolicy` and a `Workload` into a `Container`/`Pod`/`VirtualMachine`,
    /// so neither is applied as itself — and both are things a person writes
    /// inside a Stack.
    pub stack_group: &'static str,
    /// A changed field is really applied, rather than «ensure present».
    pub converges: bool,
    /// `destroy_one` removes it, so `--prune` and `destroy` can promise it.
    pub teardown: bool,
    /// Whether `metadata.namespace` does something on this Kind.
    pub namespaced: Namespaced,
    pub presence: Presence,
    /// What a `Replace` of this Kind destroys for good (ADR-0120 D4).
    pub replace_loss: ReplaceLoss,
    /// The apply may run this Kind's documents concurrently (ADR-0134): the
    /// documents of one row in parallel, the rows strictly in order. `false`
    /// on every row until O-F4, so a Kind is sequential until someone proves
    /// it need not be — and a Kind added later is not parallel by accident.
    /// `true` requires `idempotency: Measured`, and
    /// [`parallel_without_idempotency`] is the gate that says so by name.
    pub parallel_within_kind: bool,
    /// Whether applying the same document twice leaves the same state.
    pub idempotency: Idempotency,
}

/// The table. Rows are in APPLY ORDER for everything with `in_stack: true` —
/// see [`KindFacts::in_stack`] — and the rest follow.
const FACTS: &[KindFacts] = &[
    KindFacts {
        // First in apply order, deliberately: `run_layers` (cmd/stack.rs) applies
        // it before Container/VM/Pod, so a stricter ceiling declared in the SAME
        // manifest already governs the workloads the rest of that same apply is
        // about to create.
        kind: RUNTIME_POLICY,
        plural: "runtimepolicies",
        short: &["policy"],
        api_version: "policy.delonix.io/v1beta1",
        domain: Domain::Security,
        form: Form::Primary,
        in_stack: true,
        stack_group: "runtimePolicies",
        converges: true,
        // `no_teardown_reason` in `cmd/stack.rs` names why: lowering the node's
        // ceiling must never be a side effect of a manifest simply no longer
        // mentioning it.
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: SECRET,
        plural: "secrets",
        short: &["sec"],
        api_version: "core.delonix.io/v1beta1",
        domain: Domain::Artifact,
        form: Form::Primary,
        in_stack: true,
        stack_group: "secrets",
        // Converges per DOCUMENT (`secret::desired`): one that carries its
        // values (`stringData`) is compared by a keyed fingerprint, never by
        // decrypting for display; one that reads `fromEnv`/`fromEnvFile` stays
        // ensure-present, and `not_converged_reason` says why.
        converges: true,
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0086 D3 / ADR-0090: the ConfigMap-shaped sibling of `Secret`, now
        // LIVE. Same lifecycle as `Secret` — its own apply, converges per
        // document, read back by `get configs`/`describe config`, removed by
        // `delete config` — but the data is stored in CLEARTEXT (never through
        // the cred vault). That cleartext is the whole point against a Secret.
        // Applied right after `Secret` (both are consumed by the workloads
        // below) and, like `Secret`, deliberately not ownable/stamped, so no
        // stack prunes it (ADR-0090: shared content carries no owner).
        kind: CONFIG,
        plural: "configs",
        short: &["cfg"],
        api_version: "core.delonix.io/v1beta1",
        // Consumed by a workload, like `Secret` and `Image` beside it.
        domain: Domain::Artifact,
        form: Form::Primary,
        in_stack: true,
        stack_group: "configs",
        // Converges per DOCUMENT (`config_kind::desired`), exactly as `Secret`:
        // one that carries its values (`data`) is compared by a content
        // fingerprint; one that reads `fromEnv`/`fromEnvFile` stays
        // ensure-present, and `not_converged_reason` says why.
        converges: true,
        teardown: false,
        // Not namespaced, matching `Secret` beside it (both are node-global
        // key/value stores keyed by name).
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: NETWORK,
        plural: "networks",
        short: &["net"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetConnectivity,
        form: Form::Primary,
        in_stack: true,
        stack_group: "networks",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: NETWORK_ROUTE,
        plural: "networkroutes",
        short: &["nr"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetConnectivity,
        form: Form::Primary,
        in_stack: true,
        stack_group: "networkRoutes",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: NETWORK_ZONE,
        plural: "networkzones",
        short: &["nz"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetConnectivity,
        // Superseded by `Network` + `spec.provider.proxmox` (ADR-0070): the
        // networks naming a zone are folded into this Kind's document at load,
        // so it stays the executor and stops being the way to write it.
        form: Form::Sunset(NETWORK),
        in_stack: true,
        stack_group: "networkZones",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Never,
        // Its own registry (ADR-0049 addendum, mirrors NETWORK_GATEWAY): the
        // Proxmox cluster this realizes against carries no `delonix.io/stack`
        // label of its own to stamp — the zone/vnets are PENDING config in
        // `/cluster/sdn/*`, not a local resource.
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0067. BEFORE `Volume`: a volume with `spec.pool` is allocated in
        // a pool that has to be in use by then, and the teardown — the reverse
        // of this order — removes the volumes before it stops using the pool.
        // ADR-0123 D5: announced, because its two fields are the
        // administrator's policy and moved into the allowlist entry, and a
        // `Volume` with `pool:` is the use. It has no Kind to become: the
        // successor named here is the Kind that now carries the use.
        kind: STORAGE_POOL,
        plural: "storagepools",
        short: &["sp"],
        api_version: "storage.delonix.io/v1beta1",
        domain: Domain::Storage,
        form: Form::Sunset(VOLUME),
        in_stack: true,
        stack_group: "storagePools",
        converges: true,
        teardown: true,
        // A pool is a node resource. Who divides it among anyone is whoever
        // consumes the engine, with volumes and sizes.
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: VOLUME,
        plural: "volumes",
        short: &["vol"],
        api_version: "storage.delonix.io/v1beta1",
        domain: Domain::Storage,
        form: Form::Primary,
        in_stack: true,
        stack_group: "volumes",
        converges: true,
        teardown: true,
        // A plain volume is global and a `share:` one is scoped by namespace,
        // so this is the one Kind whose answer comes from the DOCUMENT.
        namespaced: Namespaced::PerDocument,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Always("the data in a volume"),
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: OBJECT_STORAGE,
        plural: "buckets",
        short: &["bkt"],
        api_version: "storage.delonix.io/v1beta1",
        domain: Domain::Storage,
        form: Form::Primary,
        in_stack: true,
        stack_group: "objectStorages",
        converges: true,
        // An object store holds a tenant's S3 data; removing it because a
        // manifest stopped naming it would orphan buckets and objects. Removal
        // is explicit — `no_teardown_reason` (cmd/stack.rs) names how. Same
        // reasoning as Image/App just below.
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: IMAGE,
        plural: "images",
        short: &["img"],
        api_version: "core.delonix.io/v1beta1",
        domain: Domain::Artifact,
        form: Form::Primary,
        in_stack: true,
        stack_group: "images",
        converges: true,
        // Shared content-addressed cache: removing it because one stack stopped
        // declaring it would pull it from under the others.
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: APP,
        plural: "apps",
        short: &[],
        api_version: "core.delonix.io/v1beta1",
        domain: Domain::Artifact,
        // ADR-0123 D1: the buildpack build moved to `kind: Image`'s
        // `build.buildpack`; an App still builds as before, and
        // `manifest convert` rewrites it.
        form: Form::Sunset(IMAGE),
        in_stack: true,
        stack_group: "apps",
        converges: true,
        // An App's output is an image — shared content-addressed cache, owned
        // by no stack. Same reasoning, same wording, as Image's row above.
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: VM,
        plural: "virtualmachines",
        short: &["vm"],
        api_version: "compute.delonix.io/v1beta1",
        domain: Domain::Compute,
        form: Form::Primary,
        in_stack: true,
        stack_group: "vms",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Always,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Always("a VM's disk"),
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: SYSTEM_CONTAINER,
        plural: "systemcontainers",
        short: &["sc"],
        // A provider-specific Kind (ADR-0086 D6): it lives in the `proxmox`
        // provider group with its own version, NOT a domain group — which keeps
        // the six domain groups free of provider specifics (ADR-0070/0071). The
        // first provider-group Kind; `v1alpha1` because the provider track moves
        // on its own cadence, independent of the domain groups' `v1beta1`.
        api_version: "proxmox.delonix.io/v1alpha1",
        domain: Domain::Compute,
        form: Form::Primary,
        in_stack: true,
        stack_group: "systemContainers",
        converges: true,
        teardown: true,
        // The provider's node has no namespace of this engine's to put it in:
        // the engine's isolation does not reach it (ADR-0058 T7).
        namespaced: Namespaced::Never,
        // Its own registry holds the provider's locator; what the container
        // IS is read back from the provider.
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Always("a container's volume"),
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: CONTAINER,
        plural: "containers",
        short: &[],
        api_version: "compute.delonix.io/v1beta1",
        domain: Domain::Compute,
        // ADR-0123 D1: the sunset successor is `Pod` — the one Kind written for
        // a container service (it was `Application` under ADR-0086 D4, which
        // ADR-0123 reverses). Announced, not rewritten (`Sunset`), so a `kind:
        // Container` still applies as a Container; the announcement points at
        // `Pod`.
        form: Form::Sunset(POD),
        in_stack: true,
        stack_group: "containers",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Always,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: POD,
        plural: "pods",
        short: &["po"],
        api_version: "compute.delonix.io/v1beta1",
        domain: Domain::Compute,
        form: Form::Primary,
        in_stack: true,
        stack_group: "pods",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Always,
        presence: Presence::Derived,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0086 D3/D5d, ADR-0090. LIVE: a convergent declarative snapshot of a
        // target `VirtualMachine` or `Volume` — it ensures a named point-in-time
        // snapshot EXISTS on that target (idempotent: created if missing, a no-op
        // if already there), and `delete`/prune removes it. The imperative `vm
        // snapshot`/`volume snapshot` stay (like `network ipam` did for
        // IPAddress). Retention policy and `Bucket`-destination offload are a
        // later phase under ADR-0090 and are NOT built here. In the stack prefix
        // AFTER the compute Kinds, since its target (VM/Volume) must exist first.
        kind: SNAPSHOT,
        plural: "snapshots",
        short: &["snap"],
        api_version: "storage.delonix.io/v1beta1",
        domain: Domain::Storage,
        form: Form::Primary,
        in_stack: true,
        stack_group: "snapshots",
        converges: true,
        teardown: true,
        // A snapshot artifact is a node resource (it lives beside the target's
        // data/disk), node-scoped like `IPPool`/`IPAddress`/`StoragePool` — on
        // `D7_NODE_SCOPED`. `metadata.namespace` does nothing on it in v1.
        namespaced: Namespaced::Never,
        // A record of its own (`<root>/snapshot/<name>.json`) answers yes/no, the
        // same shape `IPAddress` keeps beside the IPAM ledger.
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::WhenPlanned("a backup"),
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0032: a selector-matched set, DNS round-robin, no VIP. Placed
        // right after the compute Kinds it selects — a Service's own registry
        // entry is independent of them, but the match count printed on
        // `apply` is only meaningful once the workloads it names already
        // exist.
        kind: SERVICE,
        plural: "services",
        short: &["svc"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetConnectivity,
        form: Form::Primary,
        in_stack: true,
        stack_group: "services",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Always,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: INGRESS,
        plural: "ingresses",
        short: &["ing"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetExposure,
        form: Form::Compat(HTTP_ROUTE),
        in_stack: true,
        stack_group: "ingress",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Never,
        presence: Presence::Declarative,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: FIREWALL_POLICY,
        plural: "networkpolicies",
        short: &["np"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetPolicy,
        form: Form::Primary,
        in_stack: true,
        stack_group: "firewallPolicies",
        converges: true,
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::Declarative,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: NETWORK_ACCESS_RULE,
        plural: "networkaccessrules",
        short: &["nar"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetPolicy,
        form: Form::Primary,
        in_stack: true,
        stack_group: "networkAccessRules",
        converges: true,
        // Unlike `FIREWALL_POLICY`: this Kind's rule carries its own `origin`,
        // a durable identity independent of anything else on the target
        // container — so a stack CAN own and prune it.
        teardown: true,
        namespaced: Namespaced::Never,
        presence: Presence::Declarative,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: NETWORK_GATEWAY,
        plural: "routers",
        // `networkgateways` is the plural this Kind answered to before the
        // ADR-0049 D4 rename, kept as a SHORTNAME for the same reason
        // `clusters` is kept on `KubernetesCluster`: ADR-0005 promises a renamed
        // Kind keeps answering to its old name, and that promise covers the
        // generic verbs too, not only the manifest loader (where `kind:
        // NetworkGateway` already resolves, via `KIND_ALIASES`). Without it,
        // `delonix get/delete networkgateways` answered «no such resource kind»
        // — the regression #166 already fixed once, for `clusters`.
        short: &["rtr", "networkgateways"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetConnectivity,
        form: Form::Primary,
        in_stack: true,
        stack_group: "networkGateways",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Never,
        // Its own registry (ADR-0051 Phase 3): the appliance a `GatewayProvider`
        // talks to carries no `delonix.io/stack` label of its own to stamp — the
        // same reason `Service`'s record lives in ITS own registry rather than
        // on a target container.
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0046 D3: a reservation ledger routes claim addresses from. It sits
        // BEFORE `HTTPRoute` because a route with `spec.pool` claims at apply time and
        // the pool has to exist by then.
        kind: IPPOOL,
        plural: "ippools",
        short: &["pool"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetExposure,
        form: Form::Primary,
        in_stack: true,
        stack_group: "ipPools",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0086 D3/D4c, ADR-0090: a declarative claim of ONE address from the
        // `IPPool` above, now LIVE. The claim is recorded in the IPAM ledger
        // (`cmd::ipaddress`) so nothing else leases it — its own apply, converges
        // per document, read back by `get ipaddresses`/`describe ipaddress`,
        // released by `delete ipaddress`. Applied right AFTER `IPPool`, which it
        // claims from (the pool has to exist by then — the same reason `HTTPRoute`
        // follows the pool). Node-scoped (D7), like the pool.
        kind: IP_ADDRESS,
        plural: "ipaddresses",
        short: &["ip"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetExposure,
        form: Form::Primary,
        in_stack: true,
        stack_group: "ipAddresses",
        // Converges per document: `ipaddress::converge_doc` re-reserves and
        // rewrites the record in place, so a changed `address`/`pool` is applied
        // without a destroy-and-recreate.
        converges: true,
        teardown: true,
        // Node-scoped like the `IPPool` it claims from (D7) — an IPAM claim is a
        // property of the node, not of one tenant.
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: HTTP_ROUTE,
        plural: "httproutes",
        short: &["hr"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetExposure,
        form: Form::Primary,
        in_stack: true,
        stack_group: "httpRoutes",
        converges: true,
        teardown: true,
        namespaced: Namespaced::Never,
        presence: Presence::Declarative,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: GATEWAY,
        plural: "gateways",
        short: &["gw"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetExposure,
        form: Form::Primary,
        in_stack: true,
        stack_group: "gateways",
        converges: true,
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0101 (A6). This node as a declarative resource — its placement labels,
        // taints, schedulability (cordon) and overcommit. Was RESERVED (no apply);
        // A6 gives it one, writing the SAME `delonix-model::node_meta` record the
        // `node/v1` `SetNode*` RPCs write. Node-scoped (D7), a node-wide singleton;
        // it converges in place (the record is rewritten, nothing is recreated) and
        // has no teardown (removing the node's own config does not destroy the node).
        // Kept near the end of the apply order so a stack that both configures the
        // node and declares workloads sets the node up with the rest, before GitOps.
        kind: NODE,
        plural: "nodes",
        short: &[],
        api_version: "core.delonix.io/v1beta1",
        // The compute host itself — the substrate the compute Kinds run on.
        domain: Domain::Compute,
        form: Form::Primary,
        in_stack: true,
        // Applied by `stack apply -f node.yaml`, but NOT nestable in a `kind: Stack`
        // aggregate: a node is a node-wide singleton, not a tenant resource a Stack
        // groups and owns. `stack_group_absent_reason` says so.
        stack_group: "",
        converges: true,
        teardown: false,
        // Genuinely node-scoped (D7), not merely provisional like the others.
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0137. Applied after `Secret` and `RuntimePolicy` (it NAMES both:
        // the forge token and the ceiling its `admit` step checks against) and
        // before `GitOpsSource`, which is what applies what a run proposes. A
        // Pipeline whose token and ceiling are not yet written applies green and
        // fails on its first run, which is the ordering defect this row avoids.
        kind: PIPELINE,
        plural: "pipelines",
        // No shortname: `pl` collides with `Pod` and with `NetworkPolicy`, and
        // the module keeps them sparse on purpose.
        short: &[],
        api_version: "core.delonix.io/v1beta1",
        domain: Domain::Composition,
        form: Form::Primary,
        in_stack: true,
        stack_group: "pipelines",
        converges: true,
        teardown: true,
        // Two namespaces may each name their pipeline `web`.
        namespaced: Namespaced::Always,
        presence: Presence::Registry,
        // ADR-0137 D7: a `Replace` destroys the run history and nothing else.
        // The step cache is NOT in this text — an ADR-0122 entry is
        // content-addressed and shared by whatever builds the same step, so it
        // is not this Kind's to lose, and the next run after a Replace is as
        // fast as the last.
        replace_loss: ReplaceLoss::Always("the run history"),
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0021. LAST in apply order, after everything it could pull: the
        // timer it installs may fire as soon as it is written, and the stack it
        // reconciles into should already be what this same apply declared.
        // `destroy` reverses the order, so the timer goes first and nothing
        // reconciles while the rest of the stack comes down.
        kind: GITOPS_SOURCE,
        plural: "gitopssources",
        short: &["gos"],
        api_version: "core.delonix.io/v1beta1",
        domain: Domain::Composition,
        form: Form::Primary,
        in_stack: true,
        stack_group: "gitopsSources",
        converges: true,
        teardown: true,
        // A source applies INTO a namespace, and two tenants may each name
        // theirs `production`.
        namespaced: Namespaced::Always,
        presence: Presence::Registry,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    // --- Not resources of the stack: they become one of the above, or are not
    // local resources at all. ---
    KindFacts {
        // ADR-0141. `in_stack: true` and a `LAYERS` row, because F1's whole
        // claim is that the document APPLIES: a `ComputePlacement` is written,
        // read back and decides nothing. The alternative, `in_stack: false`
        // like `Environment` and `KubernetesCluster`, was measured and refused
        // — `apply` ignores such a document with a warning (stack.rs), so the
        // ONE verb the ADR promises would not reach the Kind.
        //
        // Ordered LAST of the stack layers, after `GitOpsSource`: it names a
        // target manifest and a set of destinations, and depends on nothing in
        // the manifest that declares it. Nothing below it depends on it either
        // — by D1(a) nothing is ever created from what it decides — so its
        // position is the one place a new layer cannot reorder an old one.
        kind: COMPUTE_PLACEMENT,
        plural: "computeplacements",
        // `cp` is the shell's copy and `pl` is already refused on `Pipeline`
        // for colliding; `cpl` reads as neither. Kept sparse on purpose.
        short: &["cpl"],
        api_version: "compute.delonix.io/v1beta1",
        // `v1beta1` and NOT `v1alpha1`, though F1 ships the Kind with no
        // evaluation and its spec is still answerable by F2/F3/F4. The catalog
        // leaves no choice: ADR-0086 D5 made `v1alpha1` the name of the
        // PRE-catalog spelling, and `convert_api_version` rewrites
        // `compute.delonix.io/v1alpha1` to `compute.delonix.io/v1beta1` for
        // every Kind in the nine original domain groups. A Kind born at
        // `v1alpha1` in `compute` is indistinguishable from a legacy file, so it
        // loaded with a deprecation WARNING and then failed as an unknown
        // apiVersion — measured 2026-12-14 against the real binary. A new
        // alpha-level Kind would need its own group, which ADR-0086 D6 reserves
        // for providers.
        domain: Domain::Composition,
        form: Form::Primary,
        in_stack: true,
        stack_group: "computePlacements",
        // It converges on nothing it does not own: an apply writes the record
        // and validates it. From F2 on, a re-apply re-measures — which is still
        // convergence toward the document, not toward a destination.
        converges: true,
        teardown: true,
        // `Namespaced::Never`: the destinations are this operator's own
        // kubeconfig contexts. Two namespaces naming the same context would be
        // making the same statement about the same places, and a placement
        // scoped per namespace would invite a tenant to read a context list it
        // was never shown.
        namespaced: Namespaced::Never,
        presence: Presence::Registry,
        // ADR-0141 D9. A `Replace` throws away the measurements the previous
        // decision rested on, and measurements are the only thing in the record
        // that cannot be recomputed from the document. The destinations and the
        // policy come straight back from the manifest; the p95 samples and the
        // headroom readings were taken at a moment that has passed.
        replace_loss: ReplaceLoss::Always("the measured evidence behind a past decision"),
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // Deprecated by ADR-0123 (it was ADR-0086 D4's service Kind): a `Pod`
        // with `replicas` says the same. Still lowers at load into its
        // `replicas` `Pod` INSTANCES (`cmd::application`), so like `Workload`
        // it is out of the stack cycle and not observable — the Pods it becomes
        // are. `manifest::load` announces it once per load.
        kind: APPLICATION,
        plural: "applications",
        short: &[],
        api_version: "compute.delonix.io/v1beta1",
        domain: Domain::Compute,
        form: Form::Sugar(POD),
        in_stack: false,
        stack_group: "applications",
        converges: false,
        teardown: false,
        namespaced: Namespaced::Always,
        presence: Presence::NotObservable,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // ADR-0086 D3: run-to-completion. Lowers to one `Pod` (`cmd::job`), so
        // like `Application`/`Workload` it is out of the stack cycle and not
        // observable — the Pod it becomes is.
        kind: JOB,
        plural: "jobs",
        short: &[],
        api_version: "compute.delonix.io/v1beta1",
        domain: Domain::Compute,
        form: Form::Sugar(POD),
        in_stack: false,
        stack_group: "jobs",
        converges: false,
        teardown: false,
        namespaced: Namespaced::Always,
        presence: Presence::NotObservable,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: WORKLOAD,
        plural: "workloads",
        short: &["wl"],
        api_version: "compute.delonix.io/v1beta1",
        domain: Domain::Compute,
        form: Form::Sugar(WORKLOAD_LOWERS_TO),
        in_stack: false,
        stack_group: "workloads",
        converges: false,
        teardown: false,
        // Carried onto the child it lowers to.
        namespaced: Namespaced::Always,
        presence: Presence::NotObservable,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: DEPENDENCY,
        plural: "dependencies",
        short: &["dep"],
        api_version: "networking.delonix.io/v1beta1",
        domain: Domain::NetPolicy,
        form: Form::Sugar(FIREWALL_POLICY),
        in_stack: false,
        stack_group: "dependencies",
        converges: false,
        teardown: false,
        namespaced: Namespaced::Never,
        // It has an arm in `presence()` (answering `-`) even though the load
        // lowers it away, so a document that somehow reaches `ls` is described
        // rather than called unsupported.
        presence: Presence::Declarative,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: STACK,
        plural: "stacks",
        short: &[],
        api_version: "core.delonix.io/v1beta1",
        domain: Domain::Composition,
        form: Form::Aggregate,
        in_stack: false,
        stack_group: "",
        converges: false,
        teardown: false,
        // Propagated to every child it expands into.
        namespaced: Namespaced::Always,
        presence: Presence::NotObservable,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        // Where `app deploy` sends an application. A sibling of `CLUSTER`
        // below, and declared the same way for the same reason: it is not a
        // resource of this node, it is a statement about somewhere else.
        //
        // `Form::Primary` and not `Sugar`: it lowers to nothing. No Kind is
        // created from it and nothing converges — `app deploy -e <name>` READS
        // it to learn which kubeconfig and namespace to use. That is why
        // `in_stack` is false and `presence` is `NotObservable`: a `stack
        // apply` that claimed to reconcile an environment would promise a cycle
        // that does not exist.
        //
        // `Namespaced::Never`: the environment itself belongs to no namespace.
        // It CARRIES a target namespace in its spec, which is a different
        // statement — the namespace the deploy lands in, not the one the
        // document lives in.
        kind: ENVIRONMENT,
        plural: "environments",
        short: &["env"],
        api_version: "cluster.delonix.io/v1beta1",
        domain: Domain::Composition,
        form: Form::Primary,
        in_stack: false,
        stack_group: "",
        converges: false,
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::NotObservable,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: TELEMETRY,
        plural: "telemetries",
        // `otel` and not `tel`: the thing the document configures is an
        // OpenTelemetry Collector, and `tel` reads as nothing. Kept to one.
        short: &["otel"],
        // `core` is the owner's decision (ADR-0124 D1): a Telemetry is about
        // several Kinds at once — a stack, a cluster, VMs and the engine — so
        // it belongs to none of the domain groups. `v1beta1` for the reason
        // ComputePlacement's row writes out at length: ADR-0086 D5 made
        // `v1alpha1` the name of the PRE-catalog spelling, so a Kind born there
        // is indistinguishable from a legacy file.
        api_version: "core.delonix.io/v1beta1",
        domain: Domain::Composition,
        form: Form::Primary,
        // Not in the apply, and the reason is in `stack_group_absent_reason`:
        // this slice is the DOCUMENT — the spec, what it may say, and the
        // refusals. The renderer and the `delonix-otel` system container that
        // runs the rendered configuration (ADR-0124 D2) are the slices after
        // it, and they are what turns these two columns around.
        in_stack: false,
        stack_group: "",
        converges: false,
        teardown: false,
        // `Namespaced::Never`: a pipeline collects from a stack, a cluster, VMs
        // and the engine itself, and the engine is not in anybody's namespace.
        namespaced: Namespaced::Never,
        presence: Presence::NotObservable,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
    KindFacts {
        kind: CLUSTER,
        plural: "kubernetesclusters",
        // "clusters" is not the plural (that is "kubernetesclusters", the
        // literal pluralization every other Kind here follows) — it is the
        // shortname that matches the CLI group's own name (`cluster
        // create`/`cluster apply`/...) and the one this repo's own release
        // notes (v0.69.0) and built-in manual already promised as the
        // replacement for `cluster ls`/`cluster delete`. Without it, `delonix
        // get clusters` — the exact command documented — failed with "no such
        // resource kind 'clusters'", a real regression shipped in v1.0.0.
        short: &["kc", "clusters"],
        api_version: "cluster.delonix.io/v1beta1",
        domain: Domain::Composition,
        form: Form::Primary,
        // Deliberately outside the stack cycle: it is a remote procedure over
        // SSH against hosts that already exist, not a resource of this node.
        in_stack: false,
        stack_group: "",
        converges: false,
        teardown: false,
        namespaced: Namespaced::Never,
        presence: Presence::NotObservable,
        replace_loss: ReplaceLoss::Rebuilt,
        parallel_within_kind: false,
        idempotency: Idempotency::Unproven,
    },
];

/// Facts for a CANONICAL kind name (`canonical_kind` has already run at the call
/// site), or `None` for a name this engine does not know.
pub fn facts(kind: &str) -> Option<&'static KindFacts> {
    FACTS.iter().find(|f| f.kind == kind)
}

/// Every Kind in the table, in the order it is written.
pub fn all() -> impl Iterator<Item = &'static KindFacts> {
    FACTS.iter()
}

/// The Kinds `stack apply` handles, **in apply order**. Was the `KINDS`
/// constant.
pub fn stack_kinds() -> impl DoubleEndedIterator<Item = &'static str> {
    FACTS.iter().filter(|f| f.in_stack).map(|f| f.kind)
}

/// Every group a `kind: Stack` accepts, as `(group, kind)`, **in table order**.
///
/// The Kinds that are applied as themselves come first, in apply order (the
/// table is written that way), then the two that are lowered into another Kind.
/// The expansion iterates this and never a list of its own.
pub fn stack_groups() -> impl Iterator<Item = (&'static str, &'static str)> {
    FACTS
        .iter()
        .filter(|f| !f.stack_group.is_empty())
        .map(|f| (f.stack_group, f.kind))
}

/// Old spellings of a group key, as `(spelling, canonical group)`.
///
/// A rename does not change what the document MEANS, so the old key keeps
/// loading in silence — the rule `KIND_ALIASES` already follows for the Kinds
/// themselves, and for the same reason: warning would train people to ignore
/// warnings. `tunnels:` is what the Gateway group was called while the Kind was
/// still `Tunnel`.
pub const STACK_GROUP_ALIASES: &[(&str, &str)] = &[("tunnels", "gateways")];

/// The group a Stack key names, resolving an old spelling; `None` when the key
/// is not a group at all (a typo).
pub fn resolve_stack_group(key: &str) -> Option<&'static str> {
    stack_groups()
        .map(|(g, _)| g)
        .find(|g| *g == key)
        .or_else(|| {
            STACK_GROUP_ALIASES
                .iter()
                .find(|(old, _)| *old == key)
                .map(|(_, new)| *new)
        })
}

/// The keys of a Stack `spec` that are not a group of resources.
///
/// `compose` (ADR-0127 D2) names a compose file, relative to the manifest,
/// whose services, volumes and networks are lowered into the Stack's Pods,
/// Volumes and Networks when it loads.
pub const STACK_SPEC_SCALARS: &[&str] = &["compose"];

/// Every key a Stack `spec` accepts: the groups, their old spellings, and
/// [`STACK_SPEC_SCALARS`].
pub fn stack_spec_fields() -> Vec<&'static str> {
    stack_groups()
        .map(|(g, _)| g)
        .chain(STACK_GROUP_ALIASES.iter().map(|(old, _)| *old))
        .chain(STACK_SPEC_SCALARS.iter().copied())
        .collect()
}

/// Why a Kind cannot be grouped in a Stack — `None` when it can.
///
/// The same discipline as `not_converged_reason`-style columns: a Kind either
/// has a group or writes down why not. Without it, the next Kind added to the
/// table would silently join the ones a Stack cannot hold.
pub fn stack_group_absent_reason(kind: &str) -> Option<&'static str> {
    let f = facts(kind)?;
    if !f.stack_group.is_empty() {
        return None;
    }
    Some(match kind {
        STACK => {
            "a Stack does not nest: the children would need a namespace and an owner of \
             their own, and the reconciler identifies a resource by (kind, name) — two \
             stacks reaching the same child through a third is a second writer"
        }
        CLUSTER => {
            "a KubernetesCluster is a remote procedure over SSH against hosts that already \
             exist, not a resource of this node, so `stack apply` never runs it — grouping \
             it would promise an apply that does not happen"
        }
        ENVIRONMENT => {
            "an Environment names somewhere else — a cluster, a kubeconfig and a namespace \
             that `app deploy -e` reads. Nothing is created from it and nothing converges, \
             so grouping it would promise an apply and a prune this engine never performs"
        }
        NODE => {
            "a Node is the compute host itself, a node-wide singleton — `stack apply -f node.yaml` \
             applies it, but nesting it in a `kind: Stack` aggregate would make a tenant's stack \
             own and prune the node it runs on (ADR-0101)"
        }
        TELEMETRY => {
            "a Telemetry is rendered, not applied: this slice is the document — its spec, what \
             the spec may say, and the refusals — while the renderer and the `delonix-otel` \
             system container that runs the rendered configuration are the slices after it \
             (ADR-0124 D2). Grouping it in a Stack before that supervisor exists would promise \
             an apply that nothing performs"
        }
        _ => return None,
    })
}

/// Whether the Kind belongs to the stack cycle at all.
pub fn in_stack(kind: &str) -> bool {
    facts(kind).is_some_and(|f| f.in_stack)
}

/// Whether a changed field is really applied. Was `CONVERGING_KINDS.contains`.
pub fn converges(kind: &str) -> bool {
    facts(kind).is_some_and(|f| f.converges)
}

/// Whether `destroy_one` removes it. Was `TEARDOWN_KINDS.contains`.
pub fn has_teardown(kind: &str) -> bool {
    facts(kind).is_some_and(|f| f.teardown)
}

/// What a `Replace` of `kind` destroys that no manifest can rebuild (ADR-0120
/// D4). An unknown Kind answers [`ReplaceLoss::Rebuilt`]: the table is the only
/// place that says otherwise, and a name it does not carry reaches no teardown.
pub fn replace_loss(kind: &str) -> ReplaceLoss {
    facts(kind).map_or(ReplaceLoss::Rebuilt, |f| f.replace_loss)
}

/// Whether `metadata.namespace` does anything here.
pub fn honors_namespace(kind: &str) -> bool {
    facts(kind).is_some_and(|f| f.namespaced != Namespaced::Never)
}

/// The Kinds `metadata.namespace` actually does something on, sorted.
///
/// DERIVED and not written out, because a hand-kept copy of this list is
/// exactly what this module exists to have ended. The warning that consumes it
/// said "only Container, Pod and Vm" while the table already had SEVEN — so
/// someone who wrote `namespace:` on a `kind: Stack` was being told, by a
/// warning ABOUT namespaces, that Stack has none. The condition next to it was
/// right all along (`honors_namespace`, off this same table); only the sentence
/// had drifted, which is the quiet way a message becomes wrong.
///
/// Deprecated spellings are left out: `ShareVolume` honors the field and is
/// rewritten into `Volume` at load time, so naming both would advertise a
/// spelling we are retiring. Sugar and aggregates stay — `Workload` and `Stack`
/// are things a person legitimately writes.
pub fn namespaced_kinds() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = all()
        .filter(|f| f.namespaced != Namespaced::Never)
        .filter(|f| !matches!(f.form, Form::Sunset(_)))
        .map(|f| f.kind)
        .collect();
    out.sort_unstable();
    out
}

/// The Kinds that are node-scoped — they carry no namespace, because they are a
/// property of the node itself and not of any one tenant (ADR-0086 D7). Every
/// OTHER Kind is namespaced, and its name is unique WITHIN the namespace.
///
/// This const is the source of truth for the first half of D7; the second — the
/// name-unique-per-namespace relayout, where the store key (`vms/<name>.json`)
/// and the pod netns (`pod-<name>`) become namespace-qualified, reversing
/// ADR-0069 Pending #2 — is a structural change still to land (it touches the
/// live VM adapter and needs a VM-capable environment to prove). Until then this
/// list guards the node-scoped set from drift (`is_node_scoped` and the test),
/// so the decision is recorded where the relayout will read it.
pub const D7_NODE_SCOPED: &[&str] = &[
    NODE,
    STORAGE_POOL,
    IPPOOL,
    IP_ADDRESS,
    SNAPSHOT,
    NETWORK_GATEWAY,
    RUNTIME_POLICY,
];

/// Whether a Kind is node-scoped per ADR-0086 D7. The membership is the
/// decision (`D7_NODE_SCOPED`): membership is about WHAT a Kind is, not about
/// whether its apply is built — `Node` was on the list before it had one
/// (ADR-0101 A6 gave it one since). The test cross-checks that every Kind on the
/// list really carries `Namespaced::Never`, so the list and the table cannot
/// disagree.
pub fn is_node_scoped(kind: &str) -> bool {
    facts(kind).is_some_and(|f| D7_NODE_SCOPED.contains(&f.kind))
}

// There is deliberately no `is_declarative(kind)` helper. `stack wait` decides
// on the presence MARKER the store actually returned (`-`), not on what the
// table says the Kind should return: a second path to the same answer would let
// the two disagree exactly when a Kind's presence changes — which is what
// happened to `NetworkRoute` when it gained a record of its own. The column is
// here to be DISPLAYED and to be asserted against `presence()` in the tests.

/// The domain label for display, or `-` for a Kind this engine does not know
/// (`stack ls` prints what the manifest says, including a typo).
pub fn domain_label(kind: &str) -> &'static str {
    facts(kind).map(|f| f.domain.label()).unwrap_or("-")
}

/// Whether the apply may run this Kind's documents concurrently (ADR-0134).
/// `false` for a Kind this engine does not know.
pub fn parallel_within_kind(kind: &str) -> bool {
    facts(kind).is_some_and(|f| f.parallel_within_kind)
}

/// ADR-0134 O-F2's gate: the Kinds declared `parallel_within_kind` whose apply
/// is not `Measured` idempotent, by name. Parallelism multiplies work that
/// repeats — an `Image` with `spec.build` would build once per concurrent
/// document — so the pair is a rule of the table, not a sentence in an ADR.
/// Pure over any rows, so a test can show it firing on a row the real table
/// does not have yet.
pub fn parallel_without_idempotency<'a>(
    rows: impl IntoIterator<Item = &'a KindFacts>,
) -> Vec<&'static str> {
    rows.into_iter()
        .filter(|f| f.parallel_within_kind && !matches!(f.idempotency, Idempotency::Measured(_)))
        .map(|f| f.kind)
        .collect()
}

#[cfg(test)]
mod tests {

    /// ADR-0134 O-F2: no Kind of the real table is parallel without a measured
    /// idempotency. Today none is parallel at all — O-F4 is the slice that
    /// turns on `Volume`, `Network`, `Secret` and `Config` (O4), each with the
    /// measurement that earns it.
    #[test]
    fn no_kind_is_parallel_without_measured_idempotency() {
        assert_eq!(
            parallel_without_idempotency(all()),
            Vec::<&str>::new(),
            "a Kind is `parallel_within_kind` without `Idempotency::Measured` — \
             measure it (the same documents applied twice, the same state) or \
             keep it sequential"
        );
        let parallel: Vec<&str> = all()
            .filter(|f| f.parallel_within_kind)
            .map(|f| f.kind)
            .collect();
        assert_eq!(
            parallel,
            Vec::<&str>::new(),
            "a Kind became parallel: ADR-0134 O-F4 is where that happens, with \
             the barrier of O-F3 already in place"
        );
    }

    /// The gate fires, and names the Kind: a row declared parallel without a
    /// measurement is caught; the same row with one is not.
    #[test]
    fn the_parallel_gate_names_the_kind_that_is_not_measured() {
        let mut row = *facts(VOLUME).unwrap();
        row.parallel_within_kind = true;
        row.idempotency = Idempotency::Unproven;
        let sequential = *facts(NETWORK).unwrap();
        assert_eq!(
            parallel_without_idempotency([&row, &sequential]),
            vec!["Volume"]
        );

        row.idempotency = Idempotency::Measured("applied twice, same state");
        assert!(parallel_without_idempotency([&row]).is_empty());
        assert!(
            !parallel_within_kind("Volume"),
            "the real table is untouched"
        );
        assert!(!parallel_within_kind("NoSuchKind"));
    }

    /// A `Measured` claim names its evidence: an empty text is a claim nobody
    /// can re-check.
    #[test]
    fn a_measured_idempotency_names_its_evidence() {
        for f in all() {
            if let Idempotency::Measured(why) = f.idempotency {
                assert!(
                    !why.trim().is_empty(),
                    "{}: Measured with no evidence",
                    f.kind
                );
            }
        }
    }

    /// The compiler already forces every Kind to ANSWER the `replace_loss`
    /// question — a row that omits the field does not build. What it cannot force
    /// is a TRUE answer: `Rebuilt` is the quiet default a hurried author reaches
    /// for, and a Kind whose teardown eats data would then be authorised by a
    /// blanket `--replace all` with nobody told. So this test pins the measured
    /// set. A Kind added tomorrow with a teardown fails here, and whoever added it
    /// has to either confirm its recreate loses nothing or put it in the list.
    ///
    /// Measured 2026-12-06 against the real binary (ADR-0120, measurements 7-10):
    /// `Volume` emptied a volume holding 58 bytes with `rc=0`; `SystemContainer`
    /// destroys «the container and its volume»; `VirtualMachine` discarded a live
    /// libvirt overlay. `StoragePool` was the obvious fourth suspect and is NOT
    /// one: `storage_pool::remove_for_replace` refuses while the pool holds any
    /// volume, and then deletes only its own record — «the pool itself is never
    /// deleted».
    #[test]
    fn every_kind_with_a_teardown_has_answered_what_it_destroys() {
        let declared: Vec<&str> = all()
            .filter(|f| f.replace_loss != ReplaceLoss::Rebuilt)
            .map(|f| f.kind)
            .collect();
        assert_eq!(
            declared,
            vec![
                "Volume",
                "VirtualMachine",
                "SystemContainer",
                "Snapshot",
                // ADR-0137 D7: a `Replace` of a Pipeline destroys its run
                // history, which nothing rebuilds from the document. The step
                // cache is deliberately NOT in that text — an ADR-0122 entry is
                // content-addressed and shared, so it is not this Kind's to
                // lose. Named in ADR-0120's addendum of 2026-12-14, which is
                // what this assertion asks for.
                "Pipeline",
                // ADR-0141 D9: a `Replace` throws away the measurements the
                // previous decision rested on. Everything else in the record —
                // the destinations, the residency policy, the latency budget —
                // comes straight back from the manifest; a p95 over a window
                // that has passed does not. Named in ADR-0120's addendum of
                // 2026-12-14, which is what this assertion asks for.
                "ComputePlacement",
            ],
            "the set of Kinds whose `Replace` destroys unrebuildable data changed. \
             If a Kind was ADDED here, ADR-0120 D4's scope paragraph names the set \
             and has to name it too. If one was REMOVED, say what measurement \
             showed its teardown now rebuilds."
        );

        // The other half, and the reason the exception stays narrow: a Kind that
        // tears down and rebuilds from its document keeps working under
        // `--replace all`. Counted, not listed — the names churn, the shape does not.
        let (with_teardown, rebuilt) = all().fold((0, 0), |(t, r), f| {
            if f.teardown {
                (
                    t + 1,
                    r + usize::from(f.replace_loss == ReplaceLoss::Rebuilt),
                )
            } else {
                // A Kind with no teardown reaches no destroy arm at all, so
                // `Rebuilt` is the only answer that can be right for it.
                assert_eq!(
                    f.replace_loss,
                    ReplaceLoss::Rebuilt,
                    "{} declares a loss but has no teardown to lose it in",
                    f.kind
                );
                (t, r)
            }
        });
        // 19 tear down since `Pipeline` (ADR-0137); 14 of them rebuild, which is
        // the number that did NOT move — the new Kind declares a real loss.
        assert_eq!((with_teardown, rebuilt), (20, 14));
    }

    /// `ReplaceLoss::Always`/`WhenPlanned` carry the object of «does not authorise
    /// destroying …», and `po::t` falls back to English on a miss, so a payload
    /// with no catalog entry is a silently half-Portuguese refusal. The catalog
    /// lives in the binary crate, so the assertion is there
    /// (`cmd::stack::tests::every_declared_loss_is_translated`); here we only keep
    /// the payloads reachable, which is what that test iterates.
    #[test]
    fn the_declared_losses_are_short_noun_phrases() {
        for f in all() {
            let what = match f.replace_loss {
                ReplaceLoss::Rebuilt => continue,
                ReplaceLoss::Always(w) | ReplaceLoss::WhenPlanned(w) => w,
            };
            // It is read as «… does not authorise destroying {what}», so a
            // sentence, a capital or a full stop would make the refusal ungrammatical.
            assert!(
                !what.is_empty() && !what.ends_with('.'),
                "{}: {what:?} does not read as the object of «destroying …»",
                f.kind
            );
            assert!(
                what.starts_with(|c: char| c.is_lowercase()),
                "{}: {what:?} is capitalised mid-sentence",
                f.kind
            );
        }
    }

    // Regression for a message that had drifted: the warning named three Kinds
    // ("only Container, Pod and Vm") while the table honored seven. Asserted
    // against the TABLE and not against a written-out list, so the day a Kind
    // becomes namespaced the sentence follows it without anyone remembering.
    #[test]
    fn the_namespaced_list_is_the_table_and_hides_the_deprecated_spelling() {
        let got = namespaced_kinds();
        for kind in &got {
            assert!(
                honors_namespace(kind),
                "{kind} is advertised as namespaced and the table disagrees"
            );
        }
        for f in all() {
            if f.namespaced != Namespaced::Never && !matches!(f.form, Form::Sunset(_)) {
                assert!(
                    got.contains(&f.kind),
                    "{} honors the namespace and the message never names it",
                    f.kind
                );
            }
        }
        // ShareVolume honors it AND is rewritten into Volume at load time —
        // naming it would advertise the spelling we are retiring.
        assert!(
            !got.contains(&"ShareVolume"),
            "a deprecated spelling leaked in"
        );
        // The exact shape of the drift this closes: the old sentence.
        assert!(
            got.len() > 3,
            "back down to the stale trio — the list stopped coming off the table"
        );
    }
    use super::*;

    /// **A Kind the stack applies is groupable in a Stack, or says why not.**
    /// Four were neither — `NetworkRoute`, `NetworkAccessRule`, `Service`, `App`
    /// — because the group list was written by hand next to the table instead of
    /// coming off it.
    ///
    /// The "or says why" is the THIRD state, and it is not a loosening: `Node`
    /// (ADR-0101 A6) is applied by `stack apply -f node.yaml` and is deliberately
    /// NOT nestable in a `kind: Stack` aggregate, because a tenant's stack would
    /// then own and prune the node it runs on. Before A6 the Kind had no apply
    /// (`in_stack: false`) and the question never came up; A6 gave it one and this
    /// invariant, which only knew two states, started failing on a table that was
    /// right.
    ///
    /// Nothing is lost by accepting the third state, and the reason is the test
    /// below: `a_kind_without_a_group_says_why` asserts the BICONDITIONAL over
    /// every Kind, so "no group" always comes with a written reason and a
    /// FORGOTTEN group — the defect this test exists for — still fails there. It
    /// is the shape `not_converged_reason` and `no_teardown_reason` already use.
    #[test]
    fn every_kind_applied_by_the_stack_has_a_group_or_says_why() {
        for f in all().filter(|f| f.in_stack) {
            assert!(
                !f.stack_group.is_empty() || stack_group_absent_reason(f.kind).is_some(),
                "{} is applied by `stack apply`, has no group in `kind: Stack`, and \
                 does not say why — give it a group or a stack_group_absent_reason",
                f.kind
            );
        }
    }

    /// The reverse: a Kind with no group owes the reason, and a Kind with a
    /// group owes none.
    #[test]
    fn a_kind_without_a_group_says_why() {
        for f in all() {
            let reason = stack_group_absent_reason(f.kind);
            assert_eq!(
                f.stack_group.is_empty(),
                reason.is_some(),
                "{}: the group column and stack_group_absent_reason disagree",
                f.kind
            );
        }
    }

    /// Two Kinds under one key would merge their children into one list and
    /// hand the wrong spec to one of them.
    #[test]
    fn a_group_key_is_unique_and_no_alias_shadows_it() {
        let mut seen = std::collections::BTreeSet::new();
        for (g, _) in stack_groups() {
            assert!(seen.insert(g), "group '{g}' is used by two Kinds");
        }
        for (old, new) in STACK_GROUP_ALIASES {
            assert!(!seen.contains(old), "alias '{old}' shadows a real group");
            assert!(
                seen.contains(new),
                "alias '{old}' points at '{new}', not a group"
            );
        }
    }

    /// A group is the Kind's plural in lowerCamelCase, so nobody has to look it
    /// up: `networkRoutes` for `NetworkRoute`. Three are older than the rename of
    /// their Kind and keep the key manifests already write — renaming a group
    /// breaks every published Stack, and the Kind rename did not.
    #[test]
    fn a_group_is_the_plural_of_its_kind() {
        const KEPT: &[(&str, &str)] = &[
            (INGRESS, "ingress"),
            (VM, "vms"),
            (FIREWALL_POLICY, "firewallPolicies"),
            // Renamed by the catalog v1 (ADR-0086 D3): the Kind is now `Bucket`/
            // `Router`, but the Stack group keeps its published key so existing
            // Stacks keep loading — the same treatment the three above got, where
            // the group key (`vms`, `ingress`, `firewallPolicies`) stays put
            // while the Kind's own plural moved on.
            (OBJECT_STORAGE, "objectStorages"),
            (NETWORK_GATEWAY, "networkGateways"),
        ];
        for f in all().filter(|f| !f.stack_group.is_empty()) {
            if KEPT.contains(&(f.kind, f.stack_group)) {
                continue;
            }
            assert_eq!(
                f.stack_group.to_ascii_lowercase(),
                f.plural,
                "{}: the group is not the plural of the Kind",
                f.kind
            );
        }
    }

    /// The two Kinds that are lowered still have a group, and a Stack is not one.
    #[test]
    fn lowered_kinds_are_groupable_and_the_aggregate_is_not() {
        for kind in [WORKLOAD, DEPENDENCY] {
            assert!(!facts(kind).unwrap().stack_group.is_empty(), "{kind}");
        }
        assert!(stack_group_absent_reason(STACK).is_some());
        assert!(stack_group_absent_reason(CLUSTER).is_some());
        assert_eq!(resolve_stack_group("tunnels"), Some("gateways"));
        assert_eq!(resolve_stack_group("contaienrs"), None);
    }

    /// Two rows for one Kind means half the code reads one and half the other.
    #[test]
    fn no_kind_appears_twice() {
        let mut seen = std::collections::BTreeSet::new();
        for f in all() {
            assert!(seen.insert(f.kind), "{} is duplicated in the table", f.kind);
        }
    }

    /// The reversal `destroy` relies on is only meaningful if the stack Kinds
    /// are contiguous at the head of the table: a row inserted between them
    /// changes the apply order without anyone editing an «order» anywhere.
    #[test]
    fn the_stack_kinds_are_a_contiguous_prefix() {
        let first_out = FACTS.iter().position(|f| !f.in_stack).unwrap();
        assert!(
            FACTS[first_out..].iter().all(|f| !f.in_stack),
            "a stack Kind is AFTER one that is not — the apply order changed in silence"
        );
        assert_eq!(stack_kinds().count(), first_out);
    }

    /// A Kind that does not survive the load has no apply of its own, so it
    /// cannot be part of the stack cycle — and if it were, `apply` would look
    /// for documents that no longer exist.
    #[test]
    fn a_kind_that_lowers_into_another_is_not_part_of_the_stack_cycle() {
        for f in all() {
            if matches!(f.form, Form::Sugar(_) | Form::Aggregate) {
                assert!(
                    !f.in_stack,
                    "{} is rewritten on load and is in the stack cycle",
                    f.kind
                );
                assert!(
                    !f.converges,
                    "{} is rewritten on load and claims to converge",
                    f.kind
                );
            }
        }
        // A `Compat` DOES survive — that is the whole difference, and the
        // `Ingress` proves it by being applied like any other.
        assert!(in_stack("Ingress"));
    }

    /// The pairing that `TEARDOWN_KINDS` and `no_teardown_reason` used to keep
    /// by hand: promising to remove something the destroy refuses would fail
    /// HALFWAY, after the rest of the stack is already gone.
    #[test]
    fn only_a_converging_kind_has_teardown() {
        for f in all() {
            if f.teardown {
                assert!(
                    f.converges,
                    "{} has teardown and does not converge — `--prune` promises what destroy refuses",
                    f.kind
                );
            }
        }
    }

    /// A Kind outside the stack cycle is never applied, so it can neither
    /// converge nor be torn down. Catches the copy-paste of a row.
    #[test]
    fn outside_the_cycle_it_neither_converges_nor_is_removed() {
        for f in all().filter(|f| !f.in_stack) {
            assert!(!f.converges, "{} converges outside the cycle", f.kind);
            assert!(!f.teardown, "{} has teardown outside the cycle", f.kind);
        }
    }

    /// A Kind the `apply` applies has to be observable SOMEHOW — `NotObservable`
    /// is the mark of a document that never reaches `presence()`, and a Kind in
    /// the cycle that carried it would fall through to `_ => ("?", "unsupported
    /// kind")`: printed by `ls`/`describe`, and counted as pending forever by
    /// `wait`. That is exactly what `NetworkRoute` did for several versions.
    ///
    /// The paired check lives in `stack.rs`, where `presence()` can be called:
    /// this one says the column is filled in, that one says it is TRUE.
    #[test]
    fn a_kind_in_the_stack_cycle_has_observable_presence() {
        for f in all().filter(|f| f.in_stack) {
            assert_ne!(
                f.presence,
                Presence::NotObservable,
                "{} is applied by the stack and has no presence — it would fall into «unsupported kind»",
                f.kind
            );
        }
    }

    /// ADR-0086 D7: exactly the Kinds in `D7_NODE_SCOPED` are node-scoped, and
    /// each really carries `Namespaced::Never` in the table. This locks the
    /// first (and today true) half of D7 — the node-scoped set — from drift: a
    /// node resource accidentally made namespaced, or a tenant Kind slipped into
    /// the node-scoped list. The second half (every OTHER Kind namespaced, name
    /// unique per namespace, the `vms/<name>.json`/`pod-<name>` relayout that
    /// reverses ADR-0069 #2) is a structural change still to land and is NOT
    /// asserted here.
    #[test]
    fn the_d7_node_scoped_set_is_exactly_the_node_resources() {
        for k in D7_NODE_SCOPED {
            assert_eq!(
                facts(k).unwrap().namespaced,
                Namespaced::Never,
                "{k} is in D7_NODE_SCOPED but the table does not mark it node-scoped"
            );
            assert!(is_node_scoped(k), "{k}");
        }
        // Nothing OUTSIDE the list answers `is_node_scoped` — the helper is the
        // list, so a sixth node resource has to be added here on purpose.
        for f in all() {
            assert_eq!(
                is_node_scoped(f.kind),
                D7_NODE_SCOPED.contains(&f.kind),
                "{} disagrees with D7_NODE_SCOPED",
                f.kind
            );
        }
    }

    /// The lowering target has to be a Kind that exists — a typo here sends the
    /// reader looking for a Kind the engine never had.
    #[test]
    fn the_target_of_a_lowering_exists() {
        for f in all() {
            let Some(to) = f.form.successor() else {
                continue;
            };
            // `Workload` names three, and the slash is the honest spelling.
            for k in to.split('/') {
                assert!(
                    facts(k).is_some(),
                    "{} lowers into {k}, which does not exist",
                    f.kind
                );
            }
        }
    }
}
