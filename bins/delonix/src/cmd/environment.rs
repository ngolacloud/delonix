//! `kind: Environment` — WHERE an application is deployed: a cluster or a
//! kubeconfig, a namespace, and the Helm values that make staging differ from
//! production. Named by `delonix app deploy -e <name>`.
//!
//! # The gap it closes
//!
//! `app deploy` could only ever talk to clusters THIS ENGINE made. It picks one
//! with `cluster health`, reads its kubeconfig from
//! `<state_root>/clusters/<name>-kubeconfig.yaml`, and gets the image in with
//! `cluster load`, which writes into node containers the engine owns. Every one
//! of those three steps is local by construction, so there was no path at all
//! to a staging or production cluster living somewhere else — not a flag, not a
//! manifest field. The deploy story stopped at the laptop.
//!
//! An Environment is the declaration that was missing: a named target with a
//! kubeconfig of its own. `-e staging` and `-e production` then differ by the
//! document, not by eight remembered flags.
//!
//! # Three decisions, each reversible, each stated
//!
//! 1. **The name is `Environment`, not `Deployment`.** Kubernetes owns that
//!    word, and this engine already accepts a k8s `Deployment` verbatim in
//!    `kube play`. The same noun would mean two different things in the same
//!    CLI.
//!
//! 2. **No new verb.** An Environment is not applied, created or converged —
//!    it is READ, by the one command that needs it. Hence `in_stack: false` in
//!    the catalog: a `stack apply` claiming to reconcile an environment would
//!    promise a cycle that does not exist. `app deploy -e <name>` is its only
//!    consumer, and `-e` is the whole surface.
//!
//! 3. **The MANIFEST never names a path on the node; the CLI may.** A
//!    kubeconfig is a credential — it carries a bearer token or a client key
//!    for a production control plane. A `kubeconfigFile: /home/me/.kube/prod`
//!    in a manifest is a path that means something different on every machine
//!    that reads it, and it invites the file itself into the repository. So the
//!    declarative spelling is `kubeconfigSecretRef`, resolved against this
//!    node's encrypted-at-rest vault (`delonix secret set`), and the four
//!    path-shaped spellings are refused BY NAME with the alternative in the
//!    message. `app deploy --kubeconfig <path>` stays, because an imperative
//!    flag is typed by the person running it, on the machine they are on, and
//!    is not committed anywhere.
//!
//! # What an Environment does NOT do
//!
//! It does not create the cluster, install an ingress controller, or carry
//! credentials for the registry (`delonix login` owns those). And a remote
//! environment MUST name a `registry`: `cluster load` cannot reach nodes this
//! engine does not own, so without one there is no way for the image to arrive
//! — refused up front, by name, instead of failing inside `helm` minutes later
//! with `ImagePullBackOff`.

use std::path::{Path, PathBuf};

use delonix_model::{Error, Result};
use serde::Deserialize;

use super::kinds as k;
use super::manifest::{self, ManifestDoc};

/// The key read out of the referenced Secret when the reference names none.
pub(crate) const DEFAULT_KUBECONFIG_KEY: &str = "kubeconfig";

/// The namespace an Environment that names none deploys into — the same default
/// `app deploy -n` has always had.
pub(crate) const DEFAULT_NAMESPACE: &str = "default";

/// Where an Environment deploys (ADR-0127 D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Target {
    /// This node: `app deploy` applies the project's `stack.yaml` and opens a
    /// tunnel to it. Takes none of the cluster fields.
    Compose,
    /// A Kubernetes cluster: the image, the chart, the tunnel. The default, so
    /// an Environment written before `target` existed keeps its meaning.
    #[default]
    Cluster,
    /// A VM booted from the image the project's `vm.yaml` builds, publishing
    /// the port the application listens on (ADR-0130 D4) — the native image,
    /// not the engine inside the VM (owner decision of 2026-12-13).
    Vm,
}

impl Target {
    fn as_str(self) -> &'static str {
        match self {
            Target::Compose => "compose",
            Target::Cluster => "cluster",
            Target::Vm => "vm",
        }
    }
}

/// `spec` of `kind: Environment`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct EnvironmentSpec {
    /// `compose` (this node), `cluster` (a Kubernetes cluster, the default) or
    /// `vm`. Every other field is a cluster target's.
    #[serde(default)]
    pub target: Target,
    /// A cluster THIS engine made, by name — its kubeconfig is the one
    /// `cluster create` wrote. Mutually exclusive with `kubeconfigSecretRef`.
    #[serde(default)]
    pub cluster: Option<String>,
    /// A kubeconfig held in this node's secret vault: the spelling a remote
    /// cluster uses. See decision 3 in this module's doc comment.
    #[serde(default, rename = "kubeconfigSecretRef")]
    pub kubeconfig_secret_ref: Option<KubeconfigSecretRef>,
    /// Kubernetes namespace (created when it does not exist). Default
    /// `default`; `app deploy -n` overrides it.
    #[serde(default)]
    pub namespace: Option<String>,
    /// OCI repository prefix the cluster pulls from (`ghcr.io/acme`).
    ///
    /// The image is tagged `<registry>/<app>:<tag>` and PUSHED instead of
    /// loaded. Required when the kubeconfig is a `kubeconfigSecretRef`.
    #[serde(default)]
    pub registry: Option<String>,
    /// Helm values files, resolved against the MANIFEST's directory — this is
    /// what makes `-e staging` and `-e production` different deploys.
    #[serde(default)]
    pub values: Vec<PathBuf>,
    /// Helm `--set KEY=VALUE` pairs. A `--set` on the command line is appended
    /// after these, so it wins.
    #[serde(default)]
    pub set: Vec<String>,
}

/// A kubeconfig by reference: the Secret that holds it, and the key inside it.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct KubeconfigSecretRef {
    /// Name of the `kind: Secret` (or `delonix secret set <name>`) record.
    pub name: String,
    /// Key inside it. Default [`DEFAULT_KUBECONFIG_KEY`].
    #[serde(default)]
    pub key: Option<String>,
}

/// Names accepted in the `kind: Environment` `spec`, for the unknown-field
/// warning.
pub(crate) const ENVIRONMENT_SPEC_FIELDS: &[&str] = &[
    "target",
    "cluster",
    "kubeconfigSecretRef",
    "namespace",
    "registry",
    "values",
    "set",
];

/// Spellings that name a kubeconfig FILE, refused by name with the alternative.
///
/// Each of these is what a person reaches for first, and each of them puts a
/// path — or the credential itself — into a document meant to be committed.
/// Refusing them silently (an unknown key only WARNS here) would mean the
/// deploy used some other cluster than the one the manifest appears to name:
/// the one failure mode worth an error rather than a warning.
const REFUSED_PATH_SPELLINGS: &[&str] =
    &["kubeconfig", "kubeconfigFile", "kubeconfigPath", "fromFile"];

/// Where the kubeconfig comes from, after the refusals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kubeconfig {
    /// A cluster this engine made: the path `cluster create` wrote.
    EngineCluster(String),
    /// A kubeconfig in the vault, to be written to a 0600 temp file at use.
    FromSecret { secret: String, key: String },
    /// `target: cluster` naming neither: the first healthy cluster this engine
    /// made, or one created when none is (ADR-0127 D5 — what `app deploy` with
    /// no `-e` used to do).
    Auto,
}

/// One `kind: Environment` document, resolved and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Environment {
    /// `metadata.name` — what `-e` names.
    pub name: String,
    pub kubeconfig: Kubeconfig,
    pub namespace: String,
    pub registry: Option<String>,
    /// Already resolved against the manifest's directory.
    pub values: Vec<PathBuf>,
    pub set: Vec<String>,
}

impl Environment {
    /// Is this a cluster this engine owns — so `cluster health` and
    /// `cluster load` are the right tools?
    pub fn is_engine_cluster(&self) -> bool {
        matches!(
            self.kubeconfig,
            Kubeconfig::EngineCluster(_) | Kubeconfig::Auto
        )
    }

    /// Does the deploy pick (or create) the cluster?
    pub fn is_auto(&self) -> bool {
        self.kubeconfig == Kubeconfig::Auto
    }

    /// The engine cluster this environment names, if that is what it names.
    pub fn engine_cluster(&self) -> Option<&String> {
        match &self.kubeconfig {
            Kubeconfig::EngineCluster(c) => Some(c),
            Kubeconfig::FromSecret { .. } | Kubeconfig::Auto => None,
        }
    }
}

/// Resolves one document into an [`Environment`], with every refusal this Kind
/// makes. `base` is the manifest's directory, for `values`.
pub(crate) fn resolve(doc: &ManifestDoc, base: &Path) -> Result<Environment> {
    let name = doc.metadata.name.clone();
    refuse_path_spellings(&name, &doc.spec)?;
    let spec: EnvironmentSpec = manifest::spec_of(doc)?;

    let kubeconfig = match (&spec.cluster, &spec.kubeconfig_secret_ref) {
        (Some(_), Some(_)) => {
            return Err(Error::Invalid(super::po::tf(
                "Environment '{name}': `cluster` and `kubeconfigSecretRef` both given — a \
                 cluster this engine made already HAS a kubeconfig, so the two cannot both \
                 be the source. Keep `cluster` for a local cluster, or \
                 `kubeconfigSecretRef` for one somewhere else",
                &[("name", &name)],
            )))
        }
        // Written out, `target: cluster` is the request for any cluster: the
        // first healthy one, else a new one. Left implicit, an Environment
        // with no fields is far more likely half-written than a request.
        (None, None) if spec_says_target(&doc.spec) => Kubeconfig::Auto,
        (None, None) => {
            return Err(Error::Invalid(super::po::tf(
                "Environment '{name}': no target — give `cluster: <name>` for a cluster this engine made, `kubeconfigSecretRef.name: <secret>` for one somewhere else (`delonix secret set <secret> --from-file kubeconfig=<file>`), or `target: cluster` alone for the first healthy one",
                &[("name", &name)],
            )))
        }
        (Some(c), None) => {
            if c.trim().is_empty() {
                return Err(Error::Invalid(super::po::tf(
                    "Environment '{name}': `cluster` is empty",
                    &[("name", &name)],
                )));
            }
            Kubeconfig::EngineCluster(c.clone())
        }
        (None, Some(r)) => {
            if r.name.trim().is_empty() {
                return Err(Error::Invalid(super::po::tf(
                    "Environment '{name}': `kubeconfigSecretRef.name` is empty — it names the \
                     secret that holds the kubeconfig",
                    &[("name", &name)],
                )));
            }
            let key = r
                .key
                .clone()
                .unwrap_or_else(|| DEFAULT_KUBECONFIG_KEY.to_string());
            // A secret's keys are environment-variable names (`secret set`
            // refuses the rest, because a key IS an env var at the consumer).
            // So a `key: prod.yaml` names something the vault can never hold:
            // refused here, where the field is visible, instead of at the
            // deploy as `InvalidEnvKey` with no mention of the manifest.
            if !super::secret::valid_env_name(&key) {
                return Err(Error::Invalid(super::po::tf(
                    "Environment '{name}': `kubeconfigSecretRef.key` is '{key}', which a \
                     secret cannot hold — a key is an environment-variable name (letters, \
                     digits and `_`, not starting with a digit), because that is what it \
                     becomes at the consumer. `kubeconfig` is the default",
                    &[("name", &name), ("key", &key)],
                )));
            }
            Kubeconfig::FromSecret {
                secret: r.name.clone(),
                key,
            }
        }
    };

    // A remote cluster cannot be reached by `cluster load` — see the module
    // doc. Refused HERE, where the document is read, so the message names the
    // field instead of arriving as `ImagePullBackOff` after the chart installs.
    if matches!(kubeconfig, Kubeconfig::FromSecret { .. }) && spec.registry.is_none() {
        return Err(Error::Invalid(super::po::tf(
            "Environment '{name}': `kubeconfigSecretRef` without `registry` — the image is \
             loaded into the nodes with `cluster load`, which only reaches clusters this \
             engine made. A cluster somewhere else can only PULL, so name the repository it \
             pulls from (`registry: ghcr.io/acme`) and `delonix login` to it",
            &[("name", &name)],
        )));
    }

    Ok(Environment {
        name,
        kubeconfig,
        namespace: spec
            .namespace
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string()),
        registry: spec.registry.filter(|r| !r.trim().is_empty()),
        values: spec.values.iter().map(|v| base.join(v)).collect(),
        set: spec.set.clone(),
    })
}

fn spec_says_target(spec: &serde_yaml::Value) -> bool {
    spec.get("target").is_some()
}

/// Errors when the spec carries one of [`REFUSED_PATH_SPELLINGS`].
fn refuse_path_spellings(name: &str, spec: &serde_yaml::Value) -> Result<()> {
    let Some(map) = spec.as_mapping() else {
        return Ok(());
    };
    for key in REFUSED_PATH_SPELLINGS {
        if map.contains_key(serde_yaml::Value::String((*key).to_string())) {
            return Err(Error::Invalid(super::po::tf(
                "Environment '{name}': `{key}` names a kubeconfig FILE, which this Kind \
                 refuses — the path means something different on every machine that reads \
                 the manifest, and the file is a credential for a control plane. Store it \
                 (`delonix secret set <secret> --from-file kubeconfig=<file>`) and reference it: \
                 `kubeconfigSecretRef.name: <secret>`. For a one-off on THIS machine, \
                 `delonix app deploy --kubeconfig <path>` takes the path on the command line",
                &[("name", name), ("key", key)],
            )));
        }
    }
    Ok(())
}

/// The fields only a cluster target reads.
const CLUSTER_ONLY_FIELDS: &[&str] = &[
    "cluster",
    "kubeconfigSecretRef",
    "namespace",
    "registry",
    "values",
    "set",
];

/// The target of the Environment named `want` in the manifest at `path`.
///
/// A target other than `cluster` refuses the cluster fields by name: a
/// `namespace` or `values` on a `target: compose` would be read by nothing,
/// and a field that reads as honoured and is not is the failure this Kind
/// refuses everywhere else.
pub(crate) fn target_in(path: &Path, want: &str) -> Result<Target> {
    let docs = manifest::load(path)?;
    let doc = named(&docs, path, want)?;
    let spec: EnvironmentSpec = manifest::spec_of(doc)?;
    if spec.target != Target::Cluster {
        if let Some(map) = doc.spec.as_mapping() {
            for key in CLUSTER_ONLY_FIELDS {
                if map.contains_key(serde_yaml::Value::String((*key).to_string())) {
                    return Err(Error::Invalid(super::po::tf(
                        "Environment '{name}': `{key}` is a cluster target's field, and this one is `target: {target}` — a local deploy applies the project's stack.yaml, in the namespace it names. Drop `{key}`, or make it `target: cluster`",
                        &[("name", &doc.metadata.name), ("key", key), ("target", spec.target.as_str())],
                    )));
                }
            }
        }
    }
    Ok(spec.target)
}

/// Reads the Environment named `want` out of the manifest at `path`.
pub(crate) fn from_manifest(path: &Path, want: &str) -> Result<Environment> {
    let docs = manifest::load(path)?;
    let base = path.parent().unwrap_or(Path::new("."));
    resolve(named(&docs, path, want)?, base)
}

/// The Environment document named `want`.
///
/// The not-found message LISTS the names the manifest does declare: the two
/// ways to get here are a typo and the wrong file, and the list separates them
/// in one line.
fn named<'a>(docs: &'a [ManifestDoc], path: &Path, want: &str) -> Result<&'a ManifestDoc> {
    let envs = manifest::of_kind(docs, k::ENVIRONMENT);
    if let Some(doc) = envs.iter().find(|d| d.metadata.name == want) {
        return Ok(*doc);
    }
    let names: Vec<&str> = envs.iter().map(|d| d.metadata.name.as_str()).collect();
    Err(Error::Invalid(if names.is_empty() {
        super::po::tf(
            "no `kind: Environment` document in {path} — `-e {want}` needs one \
             (`apiVersion: cluster.delonix.io/v1beta1`, `kind: Environment`, \
             `metadata.name: {want}`)",
            &[("path", &path.display().to_string()), ("want", want)],
        )
    } else {
        super::po::tf(
            "no Environment named '{want}' in {path} — it declares {names}",
            &[
                ("want", want),
                ("path", &path.display().to_string()),
                ("names", &names.join(", ")),
            ],
        )
    }))
}

/// A kubeconfig on disk, ready for `KUBECONFIG=`.
///
/// When it came out of the vault it is a 0600 temp file this struct OWNS and
/// unlinks on drop — a kubeconfig left behind in `/tmp` is a durable credential
/// for a production cluster, and a deploy that fails is exactly when nobody
/// goes back to clean up.
pub(crate) struct KubeconfigFile {
    path: PathBuf,
    owned: bool,
}

impl KubeconfigFile {
    /// An existing file nothing here created: used, never removed.
    pub fn borrowed(path: PathBuf) -> Self {
        Self { path, owned: false }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for KubeconfigFile {
    fn drop(&mut self) {
        if self.owned {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Materializes the environment's kubeconfig: the cluster's own path, or the
/// vault's value written to a private temp file.
pub(crate) fn materialize(env: &Environment) -> Result<KubeconfigFile> {
    materialize_in(env, &super::util::state_root())
}

/// [`materialize`] with the state root passed in, so the vault half is
/// testable against a temporary store instead of the node's own — and without
/// a `set_var` in a test, which `arch_fitness.py`'s `env_writes` ratchet counts
/// as debt, and rightly: a test that mutates the environment can change
/// another one's answer.
pub(crate) fn materialize_in(env: &Environment, root: &Path) -> Result<KubeconfigFile> {
    match &env.kubeconfig {
        Kubeconfig::EngineCluster(cluster) => Ok(KubeconfigFile::borrowed(
            super::kindmode::kubeconfig_path(cluster),
        )),
        // The deploy picks the cluster first and reads its kubeconfig itself.
        Kubeconfig::Auto => Err(Error::Invalid(super::po::tf(
            "Environment '{name}' picks its cluster at the deploy, so it has no kubeconfig of its own to read",
            &[("name", &env.name)],
        ))),
        Kubeconfig::FromSecret { secret, key } => {
            let store = delonix_state::SecretStore::open(root)?;
            let record = store.load(secret).map_err(|e| {
                Error::Invalid(super::po::tf(
                    "Environment '{name}': secret '{secret}' cannot be read ({err}) — \
                     `delonix secret ls` lists what this node holds, and \
                     `delonix secret set {secret} --from-file {key}=<file>` stores it",
                    &[
                        ("name", &env.name),
                        ("secret", secret),
                        ("key", key),
                        ("err", &e.to_string()),
                    ],
                ))
            })?;
            let value = record.data.get(key).ok_or_else(|| {
                let have: Vec<&str> = record.data.keys().map(String::as_str).collect();
                Error::Invalid(super::po::tf(
                    "Environment '{name}': secret '{secret}' has no key '{key}' — it holds \
                     {have}. Name the right one with `kubeconfigSecretRef.key`",
                    &[
                        ("name", &env.name),
                        ("secret", secret),
                        ("key", key),
                        ("have", &have.join(", ")),
                    ],
                ))
            })?;
            if value.trim().is_empty() {
                return Err(Error::Invalid(super::po::tf(
                    "Environment '{name}': secret '{secret}' key '{key}' is empty",
                    &[("name", &env.name), ("secret", secret), ("key", key)],
                )));
            }
            let path = delonix_state::write_private_temp("delonix-kubeconfig", value.as_bytes())?;
            Ok(KubeconfigFile { path, owned: true })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses one document the way the loader does, so the test exercises the
    /// real path (alias resolution included) and not a hand-built struct.
    fn doc(spec: &str) -> ManifestDoc {
        let text = format!(
            "apiVersion: cluster.delonix.io/v1beta1\nkind: Environment\nmetadata:\n  name: production\nspec:\n{spec}"
        );
        let docs = manifest::load_str(&text, "test").expect("the document parses");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].kind, k::ENVIRONMENT, "the alias resolved");
        docs[0].clone()
    }

    fn resolved(spec: &str) -> Environment {
        resolve(&doc(spec), Path::new("/srv/app")).expect("the spec resolves")
    }

    fn refused(spec: &str) -> String {
        match resolve(&doc(spec), Path::new("/srv/app")) {
            Err(e) => e.to_string(),
            Ok(env) => panic!("accepted: {env:?}"),
        }
    }

    #[test]
    fn a_cluster_this_engine_made_is_the_whole_spec_it_needs() {
        let env = resolved("  cluster: dv01\n");
        assert_eq!(env.kubeconfig, Kubeconfig::EngineCluster("dv01".into()));
        assert!(env.is_engine_cluster());
        assert_eq!(env.engine_cluster().map(String::as_str), Some("dv01"));
        // The namespace the engine has always defaulted to, not an empty one.
        assert_eq!(env.namespace, DEFAULT_NAMESPACE);
        assert!(env.registry.is_none());
    }

    #[test]
    fn a_kubeconfig_reference_defaults_its_key_and_keeps_the_secrets_name() {
        let env = resolved(
            "  kubeconfigSecretRef:\n    name: prod-kubeconfig\n  registry: ghcr.io/acme\n",
        );
        assert_eq!(
            env.kubeconfig,
            Kubeconfig::FromSecret {
                secret: "prod-kubeconfig".into(),
                key: DEFAULT_KUBECONFIG_KEY.into(),
            }
        );
        assert!(!env.is_engine_cluster());
        assert_eq!(env.engine_cluster(), None);
        assert_eq!(env.registry.as_deref(), Some("ghcr.io/acme"));
    }

    #[test]
    fn the_key_inside_the_secret_can_be_named() {
        let env = resolved(
            "  kubeconfigSecretRef:\n    name: vault\n    key: prod_kubeconfig\n  registry: ghcr.io/acme\n",
        );
        assert_eq!(
            env.kubeconfig,
            Kubeconfig::FromSecret {
                secret: "vault".into(),
                key: "prod_kubeconfig".into(),
            }
        );
    }

    #[test]
    fn a_target_is_mandatory_and_naming_two_is_refused() {
        // Neither: the message has to carry BOTH spellings, because which one
        // is right depends on where the cluster is, and the document does not
        // say.
        let m = refused("  namespace: web\n");
        assert!(m.contains("cluster: <name>"), "{m}");
        assert!(m.contains("kubeconfigSecretRef.name"), "{m}");
        // Both: refused rather than ranked. A cluster this engine made already
        // HAS a kubeconfig, so picking one silently would mean the deploy went
        // somewhere the document also names.
        let m = refused("  cluster: dv01\n  kubeconfigSecretRef:\n    name: prod\n");
        assert!(m.contains("both given"), "{m}");
    }

    #[test]
    fn an_empty_target_is_not_a_target() {
        assert!(refused("  cluster: \"\"\n").contains("`cluster` is empty"));
        let m = refused("  kubeconfigSecretRef:\n    name: \"\"\n  registry: ghcr.io/acme\n");
        assert!(m.contains("kubeconfigSecretRef.name"), "{m}");
    }

    #[test]
    fn a_cluster_somewhere_else_without_a_registry_is_refused_by_name() {
        // The defect this closes: `cluster load` writes into node containers
        // this engine owns, so an image for a remote cluster has no way to
        // arrive. Refused HERE, naming `registry`, instead of arriving minutes
        // later as `ImagePullBackOff` on a cluster nobody is watching.
        let m = refused("  kubeconfigSecretRef:\n    name: prod-kubeconfig\n");
        assert!(m.contains("`registry`"), "{m}");
        assert!(m.contains("cluster load"), "{m}");
        assert!(m.contains("delonix login"), "{m}");
        // And an engine cluster needs none: the load path still works there.
        assert!(resolved("  cluster: dv01\n").registry.is_none());
    }

    #[test]
    fn every_path_shaped_spelling_of_a_kubeconfig_is_refused_by_name() {
        // Four spellings, because each is what somebody reaches for first, and
        // an unknown key only WARNS here — a warning would leave the deploy
        // going to whatever cluster was handy while the manifest appears to
        // name another.
        for key in REFUSED_PATH_SPELLINGS {
            let m = refused(&format!("  {key}: /home/me/.kube/prod\n"));
            assert!(m.contains(&format!("`{key}`")), "{key}: {m}");
            // The message has to carry both ways out: the declarative one and
            // the imperative one.
            assert!(m.contains("delonix secret set"), "{key}: {m}");
            assert!(m.contains("kubeconfigSecretRef.name"), "{key}: {m}");
            assert!(m.contains("--kubeconfig"), "{key}: {m}");
        }
    }

    #[test]
    fn a_key_the_vault_could_never_hold_is_refused_at_the_document() {
        let m = refused(
            "  kubeconfigSecretRef:\n    name: vault\n    key: prod.yaml\n  registry: ghcr.io/acme\n",
        );
        assert!(m.contains("prod.yaml"), "{m}");
        assert!(m.contains("environment-variable name"), "{m}");
        assert!(m.contains("`kubeconfig` is the default"), "{m}");
    }

    #[test]
    fn values_are_resolved_against_the_manifests_directory_and_not_the_cwd() {
        // A relative `values:` in a manifest means "beside the manifest". The
        // alternative — the process's working directory — makes the same
        // document behave differently depending on where it was applied from,
        // which is the failure mode the whole Kind exists to remove.
        let env = resolved("  cluster: dv01\n  values:\n    - deploy/values-prod.yaml\n");
        assert_eq!(
            env.values,
            vec![PathBuf::from("/srv/app/deploy/values-prod.yaml")]
        );
        // An absolute one is left alone (`Path::join` of an absolute path
        // replaces, which is the behaviour wanted here).
        let abs = resolved("  cluster: dv01\n  values:\n    - /etc/delonix/prod.yaml\n");
        assert_eq!(abs.values, vec![PathBuf::from("/etc/delonix/prod.yaml")]);
    }

    #[test]
    fn the_sets_of_the_document_are_kept_in_order() {
        let env =
            resolved("  cluster: dv01\n  set:\n    - replicaCount=3\n    - ingress.tls=true\n");
        assert_eq!(env.set, vec!["replicaCount=3", "ingress.tls=true"]);
    }

    #[test]
    fn a_blank_namespace_falls_back_rather_than_installing_into_nothing() {
        assert_eq!(
            resolved("  cluster: dv01\n  namespace: \"  \"\n").namespace,
            DEFAULT_NAMESPACE
        );
    }

    #[test]
    fn the_not_found_message_lists_the_environments_the_manifest_does_declare() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delonix-manifest.yaml");
        std::fs::write(
            &path,
            "apiVersion: cluster.delonix.io/v1beta1\n\
             kind: Environment\n\
             metadata:\n  name: staging\n\
             spec:\n  cluster: dv01\n\
             ---\n\
             apiVersion: cluster.delonix.io/v1beta1\n\
             kind: Environment\n\
             metadata:\n  name: production\n\
             spec:\n  cluster: dv02\n",
        )
        .unwrap();
        // Found: the right one of the two, not the first.
        let env = from_manifest(&path, "production").unwrap();
        assert_eq!(env.engine_cluster().map(String::as_str), Some("dv02"));
        // Not found: the two ways to get here are a typo and the wrong file,
        // and the list of names is what separates them in one line.
        let m = match from_manifest(&path, "prod") {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a name the manifest does not declare resolved"),
        };
        assert!(m.contains("staging") && m.contains("production"), "{m}");
    }

    #[test]
    fn a_manifest_with_no_environment_says_what_to_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delonix-manifest.yaml");
        std::fs::write(
            &path,
            "apiVersion: delonix.io/v1\nkind: Container\nmetadata:\n  name: web\nspec:\n  image: nginx\n",
        )
        .unwrap();
        let m = match from_manifest(&path, "production") {
            Err(e) => e.to_string(),
            Ok(_) => panic!("an environment was found in a manifest that declares none"),
        };
        assert!(m.contains("kind: Environment"), "{m}");
        assert!(m.contains("cluster.delonix.io/v1beta1"), "{m}");
        assert!(m.contains("production"), "{m}");
    }

    #[test]
    fn the_kubeconfig_comes_out_of_the_vault_into_a_file_only_this_user_can_read() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let store = delonix_state::SecretStore::open(root.path()).unwrap();
        let body = "apiVersion: v1\nkind: Config\nclusters: []\n";
        store
            .save(&delonix_state::Secret {
                name: "prod-kubeconfig".into(),
                data: [("kubeconfig".to_string(), body.to_string())].into(),
                updated_unix: 1,
                version: 0,
            })
            .unwrap();
        let env = Environment {
            name: "production".into(),
            kubeconfig: Kubeconfig::FromSecret {
                secret: "prod-kubeconfig".into(),
                key: "kubeconfig".into(),
            },
            namespace: "shop".into(),
            registry: Some("ghcr.io/acme".into()),
            values: vec![],
            set: vec![],
        };
        let path;
        {
            let kube = materialize_in(&env, root.path()).unwrap();
            path = kube.path().to_path_buf();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
            // 0600: a kubeconfig is a bearer credential for a control plane,
            // and the file is in a world-readable directory.
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "mode was {mode:o}");
        }
        assert!(!path.exists(), "the credential outlived the deploy");
    }

    #[test]
    fn a_secret_or_key_that_is_not_there_is_named_rather_than_guessed() {
        let root = tempfile::tempdir().unwrap();
        let store = delonix_state::SecretStore::open(root.path()).unwrap();
        store
            .save(&delonix_state::Secret {
                name: "prod-kubeconfig".into(),
                data: [("other_config".to_string(), "apiVersion: v1\n".to_string())].into(),
                updated_unix: 1,
                version: 0,
            })
            .unwrap();
        let mk = |secret: &str, key: &str| Environment {
            name: "production".into(),
            kubeconfig: Kubeconfig::FromSecret {
                secret: secret.into(),
                key: key.into(),
            },
            namespace: "shop".into(),
            registry: Some("ghcr.io/acme".into()),
            values: vec![],
            set: vec![],
        };
        // The wrong secret: the message says how to list and how to store.
        match materialize_in(&mk("nope", "kubeconfig"), root.path()) {
            Err(e) => {
                let m = e.to_string();
                assert!(m.contains("secret ls"), "{m}");
                assert!(m.contains("--from-file"), "{m}");
            }
            Ok(_) => panic!("a secret that is not there resolved"),
        }
        // The right secret, the wrong key: the keys it DOES hold are listed,
        // which is the one line that separates a typo from a wrong secret.
        match materialize_in(&mk("prod-kubeconfig", "kubeconfig"), root.path()) {
            Err(e) => {
                let m = e.to_string();
                assert!(m.contains("other_config"), "{m}");
                assert!(m.contains("kubeconfigSecretRef.key"), "{m}");
            }
            Ok(_) => panic!("a key that is not there resolved"),
        }
    }

    #[test]
    fn a_borrowed_kubeconfig_is_never_removed() {
        // The guard only unlinks what it created. A cluster's own kubeconfig
        // lives under the state root and is used by every other command.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kubeconfig.yaml");
        std::fs::write(&path, "apiVersion: v1\n").unwrap();
        {
            let k = KubeconfigFile::borrowed(path.clone());
            assert_eq!(k.path(), path);
        }
        assert!(path.exists(), "a borrowed kubeconfig was deleted");
    }

    #[test]
    fn a_kubeconfig_out_of_the_vault_is_unlinked_when_the_guard_drops() {
        // The property that matters: a production credential does not survive
        // in /tmp after a deploy, successful or not.
        let path =
            delonix_state::write_private_temp("delonix-kubeconfig-test", b"apiVersion: v1\n")
                .unwrap();
        assert!(path.exists());
        {
            let _k = KubeconfigFile {
                path: path.clone(),
                owned: true,
            };
        }
        assert!(!path.exists(), "an owned kubeconfig was left behind");
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    fn file(body: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cluster.yaml");
        std::fs::write(
            &path,
            format!("apiVersion: cluster.delonix.io/v1beta1\nkind: Environment\nmetadata: {{ name: e }}\nspec:\n{body}"),
        )
        .unwrap();
        (dir, path)
    }

    /// No `target:` is `cluster`, as every Environment written before the
    /// field meant; a local or VM target refuses the cluster fields by name.
    #[test]
    fn the_target_defaults_to_cluster_and_a_local_one_takes_no_cluster_field() {
        let (_d, p) = file("  cluster: lab\n");
        assert_eq!(target_in(&p, "e").unwrap(), Target::Cluster);
        let (_d, p) = file("  target: compose\n");
        assert_eq!(target_in(&p, "e").unwrap(), Target::Compose);
        let (_d, p) = file("  target: vm\n");
        assert_eq!(target_in(&p, "e").unwrap(), Target::Vm);
        for field in [
            "cluster: lab",
            "namespace: x",
            "registry: r",
            "values: [v.yaml]",
            "set: [a=b]",
        ] {
            let (_d, p) = file(&format!("  target: compose\n  {field}\n"));
            let key = field.split(':').next().unwrap();
            let err = target_in(&p, "e").unwrap_err().to_string();
            assert!(
                err.contains(&format!("`{key}` is a cluster target's field")),
                "{field}: {err}"
            );
        }
        let (_d, p) = file("  target: ship\n");
        assert!(target_in(&p, "e").is_err(), "an unknown target is refused");
    }

    /// ADR-0127 D5: what `app deploy` with no `-e` used to do — the first
    /// healthy cluster, else a new one — is an Environment that says
    /// `target: cluster` and names none. Left implicit it stays refused.
    #[test]
    fn target_cluster_alone_picks_the_cluster_at_the_deploy() {
        let (_d, p) = file("  target: cluster\n");
        let env = from_manifest(&p, "e").unwrap();
        assert!(env.is_auto() && env.is_engine_cluster());
        assert_eq!(env.engine_cluster(), None);
        let (_d, p) = file("  namespace: x\n");
        let err = from_manifest(&p, "e").unwrap_err().to_string();
        assert!(
            err.contains("or `target: cluster` alone for the first healthy one"),
            "{err}"
        );
    }
}
