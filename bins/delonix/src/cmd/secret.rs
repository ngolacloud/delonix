//! `delonix secret` — runtime secret vault (Secret Manager, docker/k8s
//! style). Thin wrapper over `delonix_state::SecretStore`, which already
//! encrypts at rest (XChaCha20-Poly1305 under a local master key).
//!
//! It is the producer of the secrets that `container run --secret <name>` consumes.
//! **Values are never printed** by default (`inspect` redacts them; `--reveal`
//! is explicit opt-in) — a `secret` is routinely pasted into issues/chats.

use super::kinds as k;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use delonix_model::{Error, Result};
use delonix_state::secret::{parse_env_file, valid_name};
use delonix_state::{Secret, SecretStore};
use serde::Deserialize;

use super::manifest::{self, ManifestDoc};
use super::output;
use super::util::state_root;

/// `secret ls -o json` row (ADR-0005): name + key NAMES + count. NEVER the values.
#[derive(serde::Serialize)]
struct SecretLsRow {
    name: String,
    keys: usize,
    names: Vec<String>,
    updated_unix: u64,
    version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    used_by: Option<Vec<String>>,
}

/// Containers that reference a secret by NAME (`Container.secrets`, the names
/// `--secret <name>` resolves at spawn — never the values). `None` means the
/// container store could not be read (unknown, not "nobody"), matching the
/// same distinction `volume.rs`'s `volume_user_names`/`network.rs`'s
/// `network_user_names` already draw.
fn secret_user_names(name: &str) -> Option<Vec<String>> {
    let store = delonix_state::Store::open(state_root().join("containers")).ok()?;
    let cs = store.list().ok()?;
    Some(
        cs.into_iter()
            .filter(|c| c.secrets.iter().any(|s| s == name))
            .map(|c| c.name)
            .collect(),
    )
}

#[derive(Subcommand)]
pub enum SecretCmd {
    /// Create a secret from literals and/or a `.env` file.
    ///
    /// Refuses if the name already exists — pass `--force` to replace it, or use `secret set` to add/update keys instead.
    Create {
        name: String,
        /// `KEY=value` pair. Repeatable.
        #[arg(long = "from-literal")]
        from_literal: Vec<String>,
        /// Load `KEY=value` lines from a file (e.g. `.env`), or `-` to read them from stdin (the value never touches argv/process list).
        #[arg(value_hint = clap::ValueHint::FilePath, long = "from-env-file")]
        from_env_file: Option<PathBuf>,
        /// Store a WHOLE FILE as one value: `--from-file kubeconfig=~/.kube/prod.yaml`. Repeatable. The content never touches argv, and `-` reads it from stdin.
        #[arg(value_hint = clap::ValueHint::FilePath, long = "from-file")]
        from_file: Vec<String>,
        /// Take the value from an environment VARIABLE: `--from-env DB_PASSWORD` stores `$DB_PASSWORD` under that name, `--from-env password=PGPASSWORD` under `password`. Repeatable. The value never appears in argv, unlike `--from-literal`.
        #[arg(long = "from-env")]
        from_env: Vec<String>,
        /// Replace an EXISTING secret instead of refusing. Without it, `create` only creates — the same guarantee `kubectl create secret`/`docker secret create` give; use `secret set` to add or update keys of one that already exists without this flag.
        #[arg(short, long)]
        force: bool,
    },
    /// List the secrets (name + number of keys; values NEVER shown).
    Ls {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: crate::cmd::output::OutputFormat,
    },
    /// Show the keys of a secret (values redacted, unless `--reveal`).
    Inspect {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::secrets))]
        name: String,
        /// Reveal the VALUES in cleartext (dangerous — avoid on shared terminals).
        #[arg(long)]
        reveal: bool,
        /// Output format: `table` (default, the historical text) or `json` (ADR-0005). Redaction applies to BOTH — `--reveal` is what unlocks the values, never the format
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// Set/update keys in a secret (creates it if it does not exist).
    Set {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::secrets))]
        name: String,
        /// `KEY=value` pairs.
        pairs: Vec<String>,
        /// Store a WHOLE FILE as one value: `--from-file kubeconfig=~/.kube/prod.yaml`. Repeatable. The content never touches argv, and `-` reads it from stdin.
        #[arg(value_hint = clap::ValueHint::FilePath, long = "from-file")]
        from_file: Vec<String>,
    },
    /// Remove a key from a secret (or the whole secret with `--all`).
    Unset {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::secrets))]
        name: String,
        key: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Remove a secret.
    Rm {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::secrets))]
        names: Vec<String>,
    },
    /// Rotate one key's VALUE to a fresh random one.
    ///
    /// Distinct from `rotate-key`: this replaces a single key's value with
    /// new random bytes, and touches nothing else in the secret. Meant for
    /// values this engine or the operator mints themselves (a database
    /// password, an HMAC signing key) — an externally-issued credential
    /// (a third-party API key) still has to be rotated at the issuer and
    /// landed here with `secret set`.
    Rotate {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::secrets))]
        name: String,
        key: String,
        /// Random bytes to generate (hex-encoded, so the stored value is twice this many characters).
        #[arg(long, default_value_t = 32)]
        length: usize,
    },
    /// Rotate the host master key: re-encrypt ALL secrets with a new key.
    /// The values are preserved.
    RotateKey,
    /// Apply the `kind: Secret` documents from a manifest.
    ///
    /// Declarative — creates the secret without needing `secret create` on the
    /// CLI.
    Apply {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
}

/// `spec` of `kind: Secret` — a bag of key/value pairs encrypted at-rest,
/// consumed by `Container.secret` (env/files) and `Storage.passwordSecret`
/// (`password` key). Closes the "no CLI" gap: the secret is declared in YAML
/// instead of `delonix secret create`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct SecretSpec {
    /// Inline `KEY: value` pairs. **Plaintext in the manifest** — convenient for
    /// dev, but the value stays in cleartext in the file; for production prefer
    /// `fromEnvFile` (outside version control) or the CLI's `secret create`. Warned at apply.
    #[serde(default, rename = "stringData")]
    string_data: BTreeMap<String, String>,
    /// Path to a `KEY=value` file (e.g. `.env`) — keeps the values OUT of the
    /// manifest. Applied BEFORE `stringData` (inline overrides the file).
    #[serde(default, rename = "fromEnvFile")]
    from_env_file: Option<PathBuf>,
    /// Keys read from the PROCESS's environment at apply time.
    ///
    /// `["DB_PASSWORD"]` takes `$DB_PASSWORD` and stores it under that name;
    /// `{ password: DB_PASSWORD }` stores it under `password` instead — which is
    /// what the consumers of a secret usually want, since `Storage`/`Tunnel`/
    /// `provision` each look for a key by a fixed name.
    ///
    /// This is the form a CI job has: the value arrives as an environment
    /// variable from the runner's own secret store, and there is no file to
    /// point at and nothing to write into the manifest. Neither of the other
    /// two shapes could express it.
    #[serde(default, rename = "fromEnv")]
    from_env: Option<FromEnv>,
}

/// `fromEnv:` accepts a list of names or a `key: ENV_VAR` mapping. Two shapes
/// because the useful cases differ: a list is the shorthand when the key name
/// and the variable name are the same, and the mapping is what you need when
/// the consumer expects a fixed key (`password`) but the environment calls it
/// something else (`PGPASSWORD`).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub(crate) enum FromEnv {
    Names(Vec<String>),
    Mapped(BTreeMap<String, String>),
}

impl FromEnv {
    /// `(secret key, environment variable)` pairs, in a stable order.
    ///
    /// Both sides go through [`env_var_name`], so a leading `$` never reaches
    /// either the reader or the renderer.
    pub(crate) fn pairs(&self) -> Vec<(String, String)> {
        match self {
            FromEnv::Names(v) => v
                .iter()
                .map(|n| {
                    let n = env_var_name(n);
                    (n.clone(), n)
                })
                .collect(),
            FromEnv::Mapped(m) => m
                .iter()
                .map(|(k, v)| (k.clone(), env_var_name(v)))
                .collect(),
        }
    }
}

/// Strips a leading `$` from an environment variable name.
///
/// Two problems close here, and the second is the one that had a live bug.
///
/// A manifest written by hand naturally says `password: $PGPASSWORD` — the
/// shell habit — and a name starting with `$` names nothing, so
/// [`valid_env_name`] refused a spelling that reads as correct.
///
/// And [`spec_with_defaults`] RENDERS the variable with a `$`, so without this
/// the output of `stack apply --dry-run` was not valid input to `apply`: each
/// pass added another `$` (`$PGPASSWORD` → `$$PGPASSWORD`) and re-applying the
/// printed spec was refused. That breaks the promise the dry-run exists to make
/// — that it describes what WILL be applied — and with it the GitOps flow
/// `docs/gitops.md` publishes (plan on the PR, apply on the merge).
///
/// Normalising HERE, in the one place both the reader ([`read_env_keys`]) and
/// the renderer go through, is what keeps the two from drifting — the same
/// generator-and-reader-share-the-format discipline as `fw_rule_tail`. There is
/// no ambiguity to lose: a POSIX variable name can never begin with `$`.
fn env_var_name(s: &str) -> String {
    s.strip_prefix('$').unwrap_or(s).to_string()
}

/// Reads the named environment variables.
///
/// **A missing variable is an ERROR, not an empty value.** A secret quietly
/// holding `""` because a CI job forgot to export something is worse than an
/// apply that stops: the resource is created, the apply reports success, and
/// whatever consumes it fails later with an authentication error that names
/// nothing. All the missing names are reported at once, so a broken pipeline is
/// fixed in one pass instead of one variable per run.
pub(crate) fn read_env_keys(name: &str, from: &FromEnv) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let mut missing = Vec::new();
    for (key, var) in from.pairs() {
        if !valid_env_name(&var) {
            return Err(Error::Invalid(super::po::tf(
                "Secret '{name}': '{var}' is not a valid environment variable name",
                &[("name", name), ("var", &var)],
            )));
        }
        match std::env::var(&var) {
            Ok(v) => {
                out.insert(key, v);
            }
            Err(_) => missing.push(var),
        }
    }
    if !missing.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "Secret '{name}': these environment variables are not set: {vars} — an unset variable would store an EMPTY secret, and the failure would only surface later as an authentication error",
            &[("name", name), ("vars", &missing.join(", "))],
        )));
    }
    Ok(out)
}

/// A name that could be exported by a shell. Checked because the value goes to
/// `std::env::var`, and a name with a `=` or a space names nothing — it would
/// read as "not set" and be reported as a missing variable the user cannot fix.
pub(crate) fn valid_env_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// What a value renders as in `inspect` when it is not revealed.
const REDACTED_VALUE: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// Builds the machine view, applying the SAME redaction rule as the text path:
/// a format flag must never be a way around it. Only `--reveal` unlocks a
/// value, and it has to be typed on purpose.
///
/// This is a function and not three lines inline in `run()` for one reason: a
/// test can call it. The first version of the test built a `SecretInspect` by
/// re-implementing this `if reveal` inside the test body, which meant it proved
/// that `serde_json` serializes a map — flipping the production line to
/// `v.as_str()` unconditionally, the exact regression it existed to catch, left
/// it green. A test that cannot fail is worse than no test: it is a claim of
/// coverage over an uncovered path.
fn inspect_view(s: &Secret, reveal: bool) -> SecretInspect<'_> {
    SecretInspect {
        name: &s.name,
        keys: s.data.keys().map(String::as_str).collect(),
        data: s
            .data
            .iter()
            .map(|(k, v)| (k.as_str(), if reveal { v.as_str() } else { REDACTED_VALUE }))
            .collect(),
        revealed: reveal,
    }
}

/// The machine view of a secret (`inspect -o json`).
///
/// `keys` is listed separately from `data` because it is the field automation
/// actually wants: «does this secret carry the key my consumer looks for» is
/// answerable without ever touching a value, revealed or not.
#[derive(serde::Serialize)]
struct SecretInspect<'a> {
    name: &'a str,
    keys: Vec<&'a str>,
    data: std::collections::BTreeMap<&'a str, &'a str>,
    /// Whether `data` holds real values or the redaction marker. Without this a
    /// consumer cannot tell a redacted secret from one whose value genuinely is
    /// the marker string.
    revealed: bool,
}

/// Names accepted in the `kind: Secret` `spec`, for the unknown-field warning.
pub(crate) const SECRET_SPEC_FIELDS: &[&str] = &["stringData", "fromEnvFile", "fromEnv"];

/// What a redacted value renders as. A fixed marker, and deliberately not
/// something length-preserving like `****` — the LENGTH of a secret is itself a
/// hint, and a dry-run that leaks the shape of a password has only moved the
/// leak somewhere less obvious.
const REDACTED: &str = "<redacted>";

/// Dry-run of a `kind: Secret` — the keys, never the values.
///
/// Secret was the ONE Kind `render_with_defaults` skipped, on the reasoning that
/// there was no point reformatting `stringData`. The consequence was worse than
/// the cost: the most sensitive Kind in the manifest was also the only one with
/// no `--dry-run` at all, so the one document where you most want to check
/// «did it read the keys I meant?» before applying was the one you could not
/// check.
///
/// It is answerable without printing a single value: what a reader needs is the
/// KEY NAMES and where they came from. The values are replaced by [`REDACTED`]
/// — including the ones a `fromEnvFile` would contribute, which are not even
/// read here (resolving the file is the apply's job, and a dry-run that opened
/// it would turn planning into an I/O side effect).
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: SecretSpec = manifest::spec_of(doc)?;
    let mut out = serde_yaml::Mapping::new();
    let mut redacted = serde_yaml::Mapping::new();
    for k in spec.string_data.keys() {
        redacted.insert(
            serde_yaml::Value::from(k.clone()),
            serde_yaml::Value::from(REDACTED),
        );
    }
    out.insert(
        serde_yaml::Value::from("stringData"),
        serde_yaml::Value::Mapping(redacted),
    );
    out.insert(
        serde_yaml::Value::from("fromEnvFile"),
        match &spec.from_env_file {
            Some(p) => serde_yaml::Value::from(p.display().to_string()),
            None => serde_yaml::Value::Null,
        },
    );
    // `fromEnv` shows WHICH key comes from WHICH variable, and no value: the
    // pairing is exactly what a reader is checking before applying, and it is
    // not itself a secret. The environment is NOT read here — a plan that
    // resolved it would turn planning into a read of the caller's environment,
    // and would report differently depending on who ran it.
    out.insert(
        serde_yaml::Value::from("fromEnv"),
        match &spec.from_env {
            Some(fe) => {
                let mut m = serde_yaml::Mapping::new();
                for (key, var) in fe.pairs() {
                    // The variable NAME, verbatim — no `$` prefix. A decorated
                    // `$VAR` is not idempotent: the round-trip test feeds a
                    // dry-run's output back through the same code, and the
                    // second pass produced `$$VAR`. A `--dry-run` that does not
                    // describe what will be applied is worse than none, and the
                    // field is already called `fromEnv`.
                    m.insert(serde_yaml::Value::from(key), serde_yaml::Value::from(var));
                }
                serde_yaml::Value::Mapping(m)
            }
            None => serde_yaml::Value::Null,
        },
    );
    Ok(serde_yaml::Value::Mapping(out))
}

/// Reads and parses a `KEY=value` file, resolving the path relative to `base`
/// (the CWD for the `secret create` CLI; the MANIFEST folder for `kind: Secret` —
/// otherwise a `fromEnvFile: ./app.env` would look in the CWD of whoever runs the
/// command, not next to the manifest). Shared by `create` and `apply`.
pub(crate) fn load_env_file(base: &Path, f: &Path) -> Result<BTreeMap<String, String>> {
    // BUG FOUND (code review, live testing): the docs' own flagship example
    // — "secret value via stdin, never in argv" — was `printf 's3nha' |
    // delonix secret create db-pass`, but there was NO way to actually get a
    // piped value into a secret: `create` only had `--from-literal
    // KEY=value` (puts the value IN argv/process-list, defeating the exact
    // thing the example was demonstrating) and `--from-env-file <path>` (a
    // real file only). `-` as the env-file path now means "read from
    // stdin" — the standard Unix convention (`tar -`, `docker ... -f -`) —
    // so the documented pattern becomes real: `printf 'password=s3nha' |
    // delonix secret create db-pass --from-env-file -`.
    if f == Path::new("-") {
        use std::io::Read;
        let mut content = String::new();
        std::io::stdin()
            .read_to_string(&mut content)
            .map_err(|e| Error::Invalid(format!("reading stdin: {e}")))?;
        return Ok(parse_env_file(&content));
    }
    let path = if f.is_absolute() {
        f.to_path_buf()
    } else {
        base.join(f)
    };
    let content = std::fs::read_to_string(&path)
        .map_err(|e| Error::Invalid(format!("env-file {}: {e}", path.display())))?;
    Ok(parse_env_file(&content))
}

/// Applies the `kind: Secret` documents (called by `secret apply` and by
/// `stack apply`). Idempotent: `SecretStore::save` creates or replaces. `base` is
/// the manifest folder, to resolve `fromEnvFile` relative to it.
pub fn apply(docs: &[ManifestDoc], base: &Path) -> Result<()> {
    let store = SecretStore::open(state_root())?;
    for doc in manifest::of_kind(docs, k::SECRET) {
        let name = &doc.metadata.name;
        let spec: SecretSpec = manifest::spec_of(doc)?;

        let mut data = BTreeMap::new();
        if let Some(f) = &spec.from_env_file {
            data.extend(load_env_file(base, f)?);
        }
        // Between the file and the inline block: the environment is more
        // specific than a checked-in `.env`, and less specific than a value
        // written in this very document.
        if let Some(fe) = &spec.from_env {
            data.extend(read_env_keys(name, fe)?);
        }
        // Inline overrides the file. Warning: the values stay in cleartext in the manifest.
        if !spec.string_data.is_empty() {
            eprintln!(
                "{}",
                super::po::tf(
                    "WARNING: Secret '{name}': stringData has values in CLEARTEXT in the manifest — do not commit this to a repo; use fromEnvFile or `delonix secret create` for production",
                    &[("name", name)],
                )
            );
            data.extend(spec.string_data);
        }
        if data.is_empty() {
            return Err(Error::Invalid(super::po::tf(
                "Secret '{name}': empty — provide stringData, fromEnvFile and/or fromEnv",
                &[("name", name)],
            )));
        }
        let n = data.len();
        let previous = store.load(name).ok();
        store.save(&Secret {
            name: name.clone(),
            data,
            updated_unix: now_unix(),
            version: 0,
        })?;
        // The version is assigned by the store; read it back rather than
        // computing it twice. What changed is said by key NAME only — a value
        // never reaches a line a CI log keeps (ADR-0069 item 6).
        let now = store.load(name)?;
        let line = match previous {
            None => super::po::tf(
                "secret/{name}: created, version 1 ({n} key(s))",
                &[("name", name), ("n", &n.to_string())],
            ),
            Some(prev) if prev.data == now.data => super::po::tf(
                "secret/{name}: unchanged, version {v} ({n} key(s))",
                &[
                    ("name", name),
                    ("v", &now.version.to_string()),
                    ("n", &n.to_string()),
                ],
            ),
            Some(prev) => {
                let mut changed: Vec<&str> = now
                    .data
                    .iter()
                    .filter(|(k, v)| prev.data.get(*k) != Some(*v))
                    .map(|(k, _)| k.as_str())
                    .chain(
                        prev.data
                            .keys()
                            .filter(|k| !now.data.contains_key(*k))
                            .map(String::as_str),
                    )
                    .collect();
                changed.sort_unstable();
                super::po::tf(
                    "secret/{name}: rotated to version {v} (changed: {keys})",
                    &[
                        ("name", name),
                        ("v", &now.version.to_string()),
                        ("keys", &changed.join(", ")),
                    ],
                )
            }
        };
        println!("{line}");
    }
    Ok(())
}

/// The fields `stack plan` compares for a Secret: its key NAMES and a keyed
/// fingerprint of its values. Never a value — a plan is printed and kept.
pub(crate) const RECONCILED_SECRET_FIELDS: &[&str] = &["keys", "fingerprint"];

/// A Secret document as the reconciler sees it.
///
/// Converges only when the manifest CARRIES its values (`stringData`): a plan
/// that resolved `fromEnv` or read `fromEnvFile` would report differently
/// depending on who ran it and from where, so those stay ensure-present.
pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: SecretSpec = manifest::spec_of(doc)?;
    let carried =
        spec.from_env.is_none() && spec.from_env_file.is_none() && !spec.string_data.is_empty();
    let mut fields = BTreeMap::new();
    if carried {
        let data: BTreeMap<String, String> = spec.string_data.clone();
        fields.insert(
            "keys".into(),
            data.keys().cloned().collect::<Vec<_>>().join(","),
        );
        // No key yet on this node: nothing is stored, the plan is a `Create`
        // and the fingerprint is never compared.
        if let Some(fp) = SecretStore::fingerprint_if_keyed(&state_root(), &data)? {
            fields.insert("fingerprint".into(), fp);
        }
    }
    Ok(super::reconcile::Desired {
        kind: k::SECRET.into(),
        name: doc.metadata.name.clone(),
        fields,
        converges: carried,
        ownable: false,
    })
}

/// What the node holds, by name. Reads nothing when the node has no key.
pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    let Some(store) = SecretStore::open_existing(state_root())? else {
        return Ok(Vec::new());
    };
    Ok(store
        .list()
        .into_iter()
        .map(|s| {
            let mut f = BTreeMap::new();
            f.insert(
                "keys".into(),
                s.data.keys().cloned().collect::<Vec<_>>().join(","),
            );
            f.insert("fingerprint".into(), store.fingerprint(&s.data));
            super::reconcile::Actual {
                kind: k::SECRET.into(),
                name: s.name.clone(),
                fields: f,
                owner: None,
                last_applied: None,
                protect: false,
            }
        })
        .collect())
}

/// Lowercase hex, no dependency — the value only needs to be valid UTF-8 to
/// live in a `BTreeMap<String,String>`, and hex is the smallest encoding that
/// guarantees that without pulling in a base64 crate for one call site.
fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

use delonix_node::now_unix;

/// Splits `KEY=value` (at the FIRST `=`; the value may contain `=`).
fn parse_kv(s: &str) -> Option<(String, String)> {
    let (k, v) = s.split_once('=')?;
    if k.is_empty() {
        return None;
    }
    Some((k.to_string(), v.to_string()))
}

/// `KEY=PATH` → `(KEY, the file's contents)`, with `-` meaning stdin.
///
/// Why this exists. The vault's other three sources all carry a value that
/// fits on a line: `--from-literal` (in argv, and so in the shell history),
/// `--from-env`, and `--from-env-file` (which parses `KEY=value` LINES, not a
/// document). None of them can swallow a kubeconfig, a TLS key or a service
/// account JSON, and the workaround — `--from-literal
/// kubeconfig="$(cat ...)"` — puts a credential for a production control
/// plane into argv, where `ps` and the history file both keep it.
///
/// `kind: Environment` is what forced it: its `kubeconfigSecretRef` refuses a
/// path in the manifest and points here, so «store the file in the vault» had
/// to be one command and not a shell incantation.
fn read_from_file(spec: &str) -> Result<(String, String)> {
    read_from_file_with_home(spec, std::env::var_os("HOME").map(PathBuf::from))
}

/// [`read_from_file`] with `$HOME` passed in.
///
/// Split out so the tilde expansion is testable without writing to the process
/// environment: a `set_var` in a test is counted as new debt by
/// `arch_fitness.py`'s `env_writes` ratchet, and rightly — a test that mutates
/// the environment is a test that can change another one's answer.
fn read_from_file_with_home(spec: &str, home: Option<PathBuf>) -> Result<(String, String)> {
    let (key, path) = parse_kv(spec).ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "invalid --from-file: {spec} (use KEY=PATH)",
            &[("spec", &format!("{spec:?}"))],
        ))
    })?;
    if key.trim().is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "invalid --from-file: {spec} — the KEY before `=` is empty",
            &[("spec", &format!("{spec:?}"))],
        )));
    }
    let body = if path == "-" {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        // `~` is expanded by the shell, not by a program reading argv — so a
        // quoted `--from-file k=~/.kube/prod` arrives here literally and would
        // fail with a path nobody can see is wrong.
        let path = match (path.strip_prefix("~/"), &home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(&path),
        };
        std::fs::read_to_string(&path).map_err(|e| {
            Error::Invalid(super::po::tf(
                "--from-file {key}: cannot read {path}: {err}",
                &[
                    ("key", &key),
                    ("path", &path.display().to_string()),
                    ("err", &e.to_string()),
                ],
            ))
        })?
    };
    if body.trim().is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "--from-file {key}: the file is empty — a secret with an empty value is a \
             secret that is not there, and it fails later at the consumer instead of here",
            &[("key", &key)],
        )));
    }
    Ok((key, body))
}

pub fn run(action: SecretCmd) -> Result<()> {
    // `Apply` does not use the vault opened below (it opens its own) and resolves
    // the paths relative to the MANIFEST folder — handled separately, before opening
    // the store (avoids an unnecessary vault open). Same pattern as `stack::run`.
    if let SecretCmd::Apply { file } = action {
        let path = manifest::resolve_path(file)?;
        let docs = manifest::load(&path)?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        return apply(&docs, base);
    }
    let mut store = SecretStore::open(state_root())?;
    match action {
        // Handled at the top (does a `return`).
        SecretCmd::Apply { .. } => unreachable!("handled above"),
        SecretCmd::Create {
            name,
            from_literal,
            from_env_file,
            from_file,
            from_env,
            force,
        } => {
            if !valid_name(&name) {
                return Err(Error::coded(
                    1801,
                    Error::Invalid(super::po::tf(
                        "invalid secret name: {name}",
                        &[("name", &format!("{name:?}"))],
                    )),
                ));
            }
            // Checked BEFORE parsing any input source, so a refusal is instant
            // and never depends on an `.env` file/env var actually resolving.
            // `create` only creates (the `kubectl create secret`/`docker secret
            // create` guarantee) — `--force` is the explicit opt-in for the
            // "replace and say what was dropped" behavior below, and `secret
            // set` is the non-destructive way to touch an existing one.
            let previous = store.load(&name).ok();
            if previous.is_some() && !force {
                return Err(Error::Conflict(super::po::tf(
                    "secret '{name}' already exists — use `secret set` to add/update its keys, or `secret create --force` to replace it",
                    &[("name", &name)],
                )));
            }
            let mut data = std::collections::BTreeMap::new();
            if let Some(f) = from_env_file {
                // CLI: path relative to the CWD of whoever runs the command.
                data.extend(load_env_file(Path::new("."), &f)?);
            }
            // Between the file and the literals, the same precedence the
            // manifest uses.
            if !from_env.is_empty() {
                // `KEY=VAR` maps, a bare `VAR` keeps its own name.
                let mut mapped = std::collections::BTreeMap::new();
                for spec in &from_env {
                    match parse_kv(spec) {
                        Some((key, var)) => mapped.insert(key, var),
                        None => mapped.insert(spec.clone(), spec.clone()),
                    };
                }
                data.extend(read_env_keys(&name, &FromEnv::Mapped(mapped))?);
            }
            // Before the literals, after the env: a whole file is the most
            // specific source of the three that name their own key, and the
            // least likely to be a leftover.
            for spec in &from_file {
                let (k, v) = read_from_file(spec)?;
                data.insert(k, v);
            }
            for lit in &from_literal {
                let (k, v) = parse_kv(lit).ok_or_else(|| {
                    Error::Invalid(super::po::tf(
                        "invalid --from-literal: {lit} (use KEY=value)",
                        &[("lit", &format!("{lit:?}"))],
                    ))
                })?;
                data.insert(k, v);
            }
            if data.is_empty() {
                return Err(Error::Invalid(
                    super::po::t(
                        "empty secret — use --from-literal KEY=value, --from-file KEY=PATH, --from-env VAR and/or --from-env-file",
                    )
                    .into(),
                ));
            }
            let n = data.len();
            // **What a `--force` replace TAKES has to be said out loud.** `save`
            // writes the whole secret, so replacing an existing name drops every
            // key the new call did not repeat. Measured 2026-09-10: a secret
            // holding `a=1,b=2`, plus `secret create <it> --force --from-literal
            // c=3`, was left holding `c` alone — and the command answered
            // `created (1 key(s))`, which reads as "a new secret", not as "two
            // credentials are gone". `--force` still replaces (it has to, for
            // whoever really means to start over), but the message now names
            // what it took, and the non-destructive verb (`secret set`) is
            // pointed at.
            let existed = previous.is_some();
            let dropped: Vec<String> = previous
                .map(|old| {
                    old.data
                        .keys()
                        .filter(|k| !data.contains_key(*k))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            store.save(&Secret {
                name: name.clone(),
                data,
                updated_unix: now_unix(),
                version: 0,
            })?;
            let line = match (existed, dropped.is_empty()) {
                (false, _) => super::po::tf(
                    "secret '{name}' created ({n} key(s))",
                    &[("name", &name), ("n", &n.to_string())],
                ),
                (true, true) => super::po::tf(
                    "secret '{name}' replaced ({n} key(s))",
                    &[("name", &name), ("n", &n.to_string())],
                ),
                (true, false) => super::po::tf(
                    "secret '{name}' replaced ({n} key(s)) — {d} key(s) dropped: {keys} (use `secret set` to add keys without replacing)",
                    &[
                        ("name", &name),
                        ("n", &n.to_string()),
                        ("d", &dropped.len().to_string()),
                        ("keys", &dropped.join(", ")),
                    ],
                ),
            };
            println!("{line}");
        }
        SecretCmd::Ls { output } => {
            let output =
                crate::cmd::config::resolve_output(&crate::cmd::util::state_root(), output);
            if output == crate::cmd::output::OutputFormat::Json {
                // Key NAMES + count only — never the values (those stay redacted,
                // revealed only by `secret inspect --reveal`).
                let rows: Vec<SecretLsRow> = store
                    .list()
                    .into_iter()
                    .map(|s| SecretLsRow {
                        used_by: secret_user_names(&s.name),
                        name: s.name.clone(),
                        keys: s.data.len(),
                        names: s.data.keys().cloned().collect(),
                        updated_unix: s.updated_unix,
                        version: s.version.max(1),
                    })
                    .collect();
                return crate::cmd::output::print_json(&rows);
            }
            let mut t = output::Table::new(&["NAME", "VERSION", "KEYS", "NAMES", "AGE", "USED BY"])
                .right_align(1)
                .right_align(2);
            for s in store.list() {
                let keys: Vec<&str> = s.data.keys().map(String::as_str).collect();
                let used_by = match secret_user_names(&s.name) {
                    Some(names) if names.is_empty() => "-".to_string(),
                    Some(names) => names.join(", "),
                    None => "?".to_string(),
                };
                t.row(vec![
                    s.name.clone(),
                    s.version.max(1).to_string(),
                    s.data.len().to_string(),
                    keys.join(", "),
                    output::fmt_age(s.updated_unix),
                    used_by,
                ]);
            }
            t.print();
        }
        SecretCmd::Inspect {
            name,
            reveal,
            output,
        } => {
            let output = super::config::resolve_output(&super::util::state_root(), output);
            let s = store.load(&name)?;
            if output == output::OutputFormat::Json {
                return output::print_json(&[inspect_view(&s, reveal)]);
            }
            println!("Name:  {}", s.name);
            println!("Version: {}", s.version.max(1));
            for (k, v) in &s.data {
                // Redaction by default — the value only comes out with explicit --reveal.
                println!(
                    "  {k}={}",
                    if reveal {
                        v.clone()
                    } else {
                        "••••••".into()
                    }
                );
            }
            if !reveal && !s.data.is_empty() {
                println!(
                    "{}",
                    output::dim(super::po::t("(hidden values — use --reveal to show them)"))
                );
            }
        }
        SecretCmd::Set {
            name,
            pairs,
            from_file,
        } => {
            if pairs.is_empty() && from_file.is_empty() {
                return Err(Error::Invalid(
                    super::po::t("provide at least one KEY=value, or --from-file KEY=PATH").into(),
                ));
            }
            // Parse ALL pairs before touching the store — a bad pair must
            // fail before we ever take the lock, not half-way through.
            let mut kvs = Vec::with_capacity(pairs.len());
            for p in &pairs {
                let (k, v) = parse_kv(p).ok_or_else(|| {
                    Error::Invalid(super::po::tf(
                        "invalid pair: {p} (use KEY=value)",
                        &[("p", &format!("{p:?}"))],
                    ))
                })?;
                kvs.push((k, v));
            }
            // Read the files too before the lock, for the same reason: a path
            // that does not exist must fail before the store is touched.
            for spec in &from_file {
                kvs.push(read_from_file(spec)?);
            }
            // BUG FOUND: this used to be a naive load+mutate+save with no
            // lock — two concurrent `secret set db A=1` / `secret set db
            // B=2` (or a `stack apply` re-run racing automation) could both
            // read the same starting state and each save its own version,
            // silently dropping the other's key. `SecretStore::update` is
            // the same flock-guarded read-modify-write `Store::update`
            // already uses for container state.
            let s = store.update(&name, |s| {
                s.name = name.clone();
                for (k, v) in &kvs {
                    s.data.insert(k.clone(), v.clone());
                }
                s.updated_unix = now_unix();
                true
            })?;
            println!(
                "{}",
                super::po::tf(
                    "secret '{name}' updated ({n} key(s))",
                    &[("name", &name), ("n", &s.data.len().to_string())],
                )
            );
        }
        SecretCmd::Unset { name, key, all } => {
            if all {
                store.remove(&name)?;
                println!(
                    "{}",
                    super::po::tf("secret '{name}' removed", &[("name", &name)])
                );
                return Ok(());
            }
            let k = key.ok_or_else(|| {
                Error::Invalid(super::po::t("say which key to remove (or --all)").into())
            })?;
            store.load(&name)?; // distinct "secret not found" vs. "key not found" below
            let mut removed = false;
            store.update(&name, |s| {
                removed = s.data.remove(&k).is_some();
                if removed {
                    s.updated_unix = now_unix();
                }
                removed
            })?;
            if !removed {
                return Err(Error::Invalid(super::po::tf(
                    "key '{k}' does not exist in '{name}'",
                    &[("k", &k), ("name", &name)],
                )));
            }
            println!(
                "{}",
                super::po::tf(
                    "key '{k}' removed from '{name}'",
                    &[("k", &k), ("name", &name)],
                )
            );
        }
        SecretCmd::Rm { names } => super::container::for_each_id(&names, |name| {
            store.remove(name)?;
            // The event log had NO record of any secret/volume/storage lifecycle
            // operation — only containers. A credential being destroyed is exactly
            // what an operator needs to find in `system events` afterwards. The
            // NAME only: values never leave the vault, and events are deliberately
            // short (see `events.rs` on PIPE_BUF atomicity).
            delonix_node::events::emit(&state_root(), "secret", "remove", name, name, None);
            println!(
                "{}",
                super::po::tf("secret '{name}' removed", &[("name", name)])
            );
            Ok(())
        })?,
        SecretCmd::Rotate { name, key, length } => {
            if length == 0 {
                return Err(Error::Invalid(
                    super::po::t("length must be greater than zero").into(),
                ));
            }
            // Distinct "no such secret" vs. "no such key" — same pattern as `Unset`.
            store.load(&name)?;
            let mut buf = vec![0u8; length];
            delonix_state::cred_vault::random_bytes(&mut buf)?;
            let value = hex_encode(&buf);
            let mut rotated = false;
            store.update(&name, |s| {
                rotated = s.data.contains_key(&key);
                if rotated {
                    s.data.insert(key.clone(), value.clone());
                    s.updated_unix = now_unix();
                }
                rotated
            })?;
            if !rotated {
                return Err(Error::Invalid(super::po::tf(
                    "key '{k}' does not exist in '{name}' — rotate only replaces a key that is already there (use `secret set` to add one)",
                    &[("k", &key), ("name", &name)],
                )));
            }
            println!(
                "{}",
                super::po::tf(
                    "key '{k}' in '{name}' rotated to a fresh random value",
                    &[("k", &key), ("name", &name)],
                )
            );
        }
        SecretCmd::RotateKey => {
            store.rotate_key()?;
            println!(
                "{}",
                super::po::t("master key rotated — all secrets re-encrypted with the new key")
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        hex_encode, inspect_view, parse_kv, read_env_keys, read_from_file,
        read_from_file_with_home, valid_env_name, FromEnv, Secret,
    };
    use delonix_state::SecretStore;
    use std::collections::BTreeMap;

    #[test]
    fn hex_encode_produces_lowercase_and_the_right_length() {
        assert_eq!(hex_encode(&[0x00, 0xab, 0xff]), "00abff");
        assert_eq!(hex_encode(&[]), "");
    }

    /// Rotating replaces ONLY the requested key, generates a value DIFFERENT
    /// from the old one, and never touches any other key of the same secret.
    #[test]
    fn rotate_produces_different_value_preserves_other_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SecretStore::open(tmp.path()).unwrap();
        let mut data = BTreeMap::new();
        data.insert("PASSWORD".to_string(), "old-value".to_string());
        data.insert("OTHER".to_string(), "untouched".to_string());
        store
            .save(&Secret {
                name: "s".into(),
                data,
                updated_unix: 0,
                version: 0,
            })
            .unwrap();

        let mut buf = [0u8; 16];
        delonix_state::cred_vault::random_bytes(&mut buf).unwrap();
        let new_value = hex_encode(&buf);
        let mut rotated = false;
        store
            .update("s", |s| {
                rotated = s.data.contains_key("PASSWORD");
                if rotated {
                    s.data.insert("PASSWORD".to_string(), new_value.clone());
                }
                rotated
            })
            .unwrap();
        assert!(rotated);

        let s = store.load("s").unwrap();
        assert_eq!(
            s.data.get("PASSWORD").map(String::as_str),
            Some(new_value.as_str())
        );
        assert_ne!(
            s.data.get("PASSWORD").map(String::as_str),
            Some("old-value")
        );
        assert_eq!(s.data.get("OTHER").map(String::as_str), Some("untouched"));
    }

    /// A key that does not exist is REFUSED, never created pretending to be
    /// a rotation — the same discipline as `secret unset`.
    #[test]
    fn rotate_refuses_unknown_key() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SecretStore::open(tmp.path()).unwrap();
        let mut data = BTreeMap::new();
        data.insert("PASSWORD".to_string(), "v".to_string());
        store
            .save(&Secret {
                name: "s".into(),
                data,
                updated_unix: 0,
                version: 0,
            })
            .unwrap();

        let mut rotated = false;
        store
            .update("s", |s| {
                rotated = s.data.contains_key("MISSING");
                rotated
            })
            .unwrap();
        assert!(!rotated, "an unknown key must not report a rotation");

        // The secret is untouched.
        let s = store.load("s").unwrap();
        assert_eq!(s.data.get("PASSWORD").map(String::as_str), Some("v"));
        assert!(!s.data.contains_key("MISSING"));
    }

    #[test]
    fn parse_kv_cuts_at_the_first_equals() {
        assert_eq!(parse_kv("K=v"), Some(("K".into(), "v".into())));
        // The value may contain '=' (e.g. a base64 token with padding).
        assert_eq!(
            parse_kv("TOKEN=ab==cd"),
            Some(("TOKEN".into(), "ab==cd".into()))
        );
        // An empty key is not valid.
        assert_eq!(parse_kv("=v"), None);
        assert_eq!(parse_kv("semigual"), None);
    }

    /// **The property that matters**: the dry-run shows the KEYS and never a
    /// value. Without this, the most sensitive Kind in the manifest was the only
    /// one with no `--dry-run` — the place you most want to confirm "did it read
    /// the keys I meant?" was the only one where you could not confirm it.
    #[test]
    fn a_secrets_dry_run_shows_the_keys_and_never_the_values() {
        let doc: super::ManifestDoc = serde_yaml::from_str(
            "apiVersion: delonix.io/v1\nkind: Secret\nmetadata: { name: s }\nspec:\n  stringData: { password: hunter2, token: abc123 }\n",
        )
        .unwrap();
        let out = serde_yaml::to_string(&super::spec_with_defaults(&doc).unwrap()).unwrap();
        assert!(out.contains("password"), "{out}");
        assert!(out.contains("token"), "{out}");
        assert!(!out.contains("hunter2"), "value leaked: {out}");
        assert!(!out.contains("abc123"), "value leaked: {out}");
        assert_eq!(out.matches(super::REDACTED).count(), 2);
    }

    /// A `fromEnvFile` is not opened for the dry-run: resolving the file is the
    /// apply's job, and a plan that read it would make planning an I/O side
    /// effect. The path appears; the contents never do.
    #[test]
    fn the_dry_run_does_not_open_the_fromenvfile() {
        let doc: super::ManifestDoc = serde_yaml::from_str(
            "apiVersion: delonix.io/v1\nkind: Secret\nmetadata: { name: s }\nspec: { fromEnvFile: /does/not/exist/app.env }\n",
        )
        .unwrap();
        // Does not fail even though the file does not exist — proof it was not read.
        let out = serde_yaml::to_string(&super::spec_with_defaults(&doc).unwrap()).unwrap();
        assert!(out.contains("/does/not/exist/app.env"), "{out}");
    }

    #[test]
    fn an_unset_variable_is_an_error_not_an_empty_secret() {
        // The failure this refuses: a CI job forgets to export something, the
        // secret is created holding "", the apply reports success, and whatever
        // consumes it fails much later with an authentication error that names
        // nothing. Stopping here is the only place the cause is still visible.
        let var = format!("DLX_TEST_ABSENT_{}", std::process::id());
        std::env::remove_var(&var);
        let e = read_env_keys("s", &FromEnv::Names(vec![var.clone()])).unwrap_err();
        let msg = e.to_string();
        assert!(
            msg.contains(&var),
            "the error must name the variable: {msg}"
        );

        // Every missing name at once — a broken pipeline is fixed in one pass,
        // not one variable per run.
        let a = format!("DLX_TEST_A_{}", std::process::id());
        let b = format!("DLX_TEST_B_{}", std::process::id());
        let e = read_env_keys("s", &FromEnv::Names(vec![a.clone(), b.clone()])).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains(&a) && msg.contains(&b), "{msg}");
    }

    #[test]
    fn the_mapping_stores_under_the_key_the_consumer_expects() {
        // The reason the mapped shape exists: `Storage`/`Tunnel`/`provision`
        // each look for a key by a FIXED name (`password`, `token`), and the
        // environment rarely calls it that.
        let var = format!("DLX_TEST_PW_{}", std::process::id());
        std::env::set_var(&var, "s3cr3t");

        let got = read_env_keys("s", &FromEnv::Names(vec![var.clone()])).unwrap();
        assert_eq!(got.get(&var).map(String::as_str), Some("s3cr3t"));

        let mut m = BTreeMap::new();
        m.insert("password".to_string(), var.clone());
        let got = read_env_keys("s", &FromEnv::Mapped(m)).unwrap();
        assert_eq!(got.get("password").map(String::as_str), Some("s3cr3t"));
        assert!(!got.contains_key(&var), "only the mapped key is stored");

        // An empty value that was DELIBERATELY exported is kept: "set to
        // nothing" is a different statement from "not set", and only the
        // second is an error.
        let empty = format!("DLX_TEST_EMPTY_{}", std::process::id());
        std::env::set_var(&empty, "");
        let got = read_env_keys("s", &FromEnv::Names(vec![empty.clone()])).unwrap();
        assert_eq!(got.get(&empty).map(String::as_str), Some(""));

        std::env::remove_var(&var);
        std::env::remove_var(&empty);
    }

    #[test]
    fn an_invalid_variable_name_is_refused_not_read_as_absent() {
        // Without this check a name with a `=` or a space reads as "not set"
        // and gets reported as a missing variable the user cannot possibly
        // export — the error would point at the wrong thing.
        for bad in ["", "1ABC", "A B", "A=B", "A-B", "A.B"] {
            assert!(!valid_env_name(bad), "{bad:?} should be refused");
        }
        for ok in ["A", "_x", "DB_PASSWORD", "A1"] {
            assert!(valid_env_name(ok), "{ok:?} should be accepted");
        }
        let e = read_env_keys("s", &FromEnv::Names(vec!["A B".into()])).unwrap_err();
        assert!(e
            .to_string()
            .contains("not a valid environment variable name"));
    }

    /// The dry-run RENDERS the variable with a `$`, so its output has to be
    /// valid INPUT — otherwise `stack apply --dry-run` does not describe what
    /// will be applied, and the published GitOps flow (plan on the PR, apply on
    /// the merge) breaks on the most sensitive Kind there is.
    ///
    /// Reverting `env_var_name` makes this fail: the pair comes back as
    /// `$PGPASSWORD`, the render adds a second `$`, and the round-trip drifts
    /// one `$` per pass.
    #[test]
    fn a_dollar_sign_before_the_variable_does_not_accumulate_across_round_trips() {
        let mapped = FromEnv::Mapped(BTreeMap::from([(
            "password".to_string(),
            "$PGPASSWORD".to_string(),
        )]));
        assert_eq!(
            mapped.pairs(),
            vec![("password".to_string(), "PGPASSWORD".to_string())],
            "the `$` is presentation, it is not part of the variable name"
        );

        // The list form normalises the KEY too — a secret key called
        // `$DATABASE_URL` is not what anyone writing the shell habit meant.
        let names = FromEnv::Names(vec!["$DATABASE_URL".to_string()]);
        assert_eq!(
            names.pairs(),
            vec![("DATABASE_URL".to_string(), "DATABASE_URL".to_string())]
        );

        // And with it normalised, the name now passes the validator that used
        // to refuse it — which is the second half of the same bug.
        for (_, var) in mapped.pairs() {
            assert!(valid_env_name(&var), "{var:?} should be accepted");
        }
    }

    /// `-o json` must obey the SAME redaction as the text path. A format flag
    /// that also unlocked values would make `--reveal` decorative, and the leak
    /// would be silent — the JSON looks the same either way to whoever is
    /// piping it somewhere.
    ///
    /// It calls `inspect_view`, the function PRODUCTION calls. The first
    /// version of this test rebuilt the redaction inside the test body, so
    /// reverting the production line left it green — it was asserting that
    /// serde works. Caught in adversarial review of this same series.
    #[test]
    fn the_json_format_is_not_a_way_to_bypass_redaction() {
        let s = Secret {
            name: "s".into(),
            data: BTreeMap::from([("password".to_string(), "SUPERSECRET".to_string())]),
            updated_unix: 0,
            version: 0,
        };
        for reveal in [false, true] {
            let out = serde_json::to_string(&inspect_view(&s, reveal)).unwrap();
            assert_eq!(
                out.contains("SUPERSECRET"),
                reveal,
                "the value may only appear with --reveal (reveal={reveal})"
            );
            // The key is NOT a secret, and it is what a consumer checks.
            assert!(out.contains("password"));
        }
    }

    #[test]
    fn from_file_stores_the_whole_document_and_not_a_line_of_it() {
        // The property that matters: a kubeconfig is MULTI-LINE and contains
        // `=` inside base64 padding. `--from-env-file` would parse it as
        // KEY=value lines and keep almost nothing; this keeps the bytes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prod.yaml");
        let body =
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: QUJD==\n";
        std::fs::write(&path, body).unwrap();
        let (key, value) = read_from_file(&format!("kubeconfig={}", path.display())).unwrap();
        assert_eq!(key, "kubeconfig");
        assert_eq!(value, body);
    }

    #[test]
    fn from_file_refuses_the_shapes_that_would_store_the_wrong_thing() {
        let dir = tempfile::tempdir().unwrap();
        // No `=`: the whole argument would otherwise become a key with no value.
        match read_from_file("kubeconfig") {
            Err(e) => assert!(e.to_string().contains("KEY=PATH"), "{e}"),
            Ok(v) => panic!("accepted a --from-file with no `=`: {v:?}"),
        }
        // An empty key: `parse_kv` catches the bare `=`, and the trim catches
        // the one it lets through — a key of nothing but spaces.
        match read_from_file("=/etc/hosts") {
            Err(e) => assert!(e.to_string().contains("KEY=PATH"), "{e}"),
            Ok(v) => panic!("accepted an empty key: {v:?}"),
        }
        match read_from_file("  =/etc/hosts") {
            Err(e) => assert!(e.to_string().contains("empty"), "{e}"),
            Ok(v) => panic!("accepted a blank key: {v:?}"),
        }
        // A path that is not there: named, with the key, because the message
        // is the only place the typo is visible.
        let missing = dir.path().join("nope.yaml");
        match read_from_file(&format!("kubeconfig={}", missing.display())) {
            Err(e) => {
                let m = e.to_string();
                assert!(m.contains("kubeconfig"), "{m}");
                assert!(m.contains("nope.yaml"), "{m}");
            }
            Ok(v) => panic!("accepted a missing file: {v:?}"),
        }
        // An empty file: refused here rather than at the consumer, where the
        // symptom is an unauthenticated request and not a missing secret.
        let empty = dir.path().join("empty.yaml");
        std::fs::write(&empty, "   \n").unwrap();
        match read_from_file(&format!("kubeconfig={}", empty.display())) {
            Err(e) => assert!(e.to_string().contains("empty"), "{e}"),
            Ok(v) => panic!("accepted an empty file: {v:?}"),
        }
    }

    #[test]
    fn from_file_expands_a_leading_tilde_because_a_quoted_one_reaches_us_literally() {
        // `--from-file k=~/x` quoted (or written in a script) arrives with the
        // tilde intact: the shell only expands an UNQUOTED one. Without this
        // the failure is a path nobody can see is wrong.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kube.yaml"), "apiVersion: v1\n").unwrap();
        let home = Some(dir.path().to_path_buf());
        assert_eq!(
            read_from_file_with_home("kubeconfig=~/kube.yaml", home)
                .unwrap()
                .1,
            "apiVersion: v1\n"
        );
        // No HOME: the tilde is left alone rather than silently becoming a
        // relative path, so the error names the path that was actually tried.
        match read_from_file_with_home("kubeconfig=~/kube.yaml", None) {
            Err(e) => assert!(e.to_string().contains("~/kube.yaml"), "{e}"),
            Ok(v) => panic!("a tilde resolved with no HOME: {v:?}"),
        }
    }
}
