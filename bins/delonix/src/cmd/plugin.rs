//! `delonix plugin` — Kinds a third party teaches this engine (ADR-0159).
//!
//! A plugin is one signed JSON document. This module fetches it, checks it,
//! keeps it under `<root>/plugins/installed/`, and answers for its Kinds in
//! `validate`, `explain` and `api-resources`. It runs nothing of it, and no
//! command applies its Kinds: [`refuse`] is what every acting command meets.
//!
//! What a document may say, and the schema check, are in
//! [`delonix_stack::plugin`]; this is the disk, the network and the messages.

use std::path::{Path, PathBuf};

use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;
use delonix_model::{Error, Result};
use delonix_stack::plugin::{self as model, PluginDocument, PluginIndex, PluginKind};
use serde::{Deserialize, Serialize};

use super::manifest::ManifestDoc;
use super::output::{self, OutputFormat};
use super::po::{t, tf};

const ENGINE: &str = env!("CARGO_PKG_VERSION");

/// The index this project publishes, known without `plugin index add`
/// (ADR-0159 D9): a name no index of the operator has is looked up here.
const BUILT_IN_INDEX: &str = "official";
const BUILT_IN_INDEX_LOCATION: &str = "oci://ghcr.io/ngolacloud/delonix-plugins";
const BUILT_IN_INDEX_KEY: &str = "-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE1qQ8PDjClj2HU1iFjTAoxcuYMHQu
WQAL5TdpfSgsvhdn34ouwRsGboNDzbGlQ36jiYVx7d1Uub//9a2RLqstXQ==
-----END PUBLIC KEY-----
";

/// What a plugin is in a registry: one layer, the document, with the signature
/// in an annotation of it.
const MEDIA_TYPE: &str = "application/vnd.delonix.plugin.v1+json";
const SIGNATURE_ANNOTATION: &str = "io.delonix.plugin.signature";

#[derive(Subcommand)]
pub enum PluginCmd {
    /// Install a plugin by name, from an index, or from a local document.
    ///
    /// A name is looked up in the indexes added with `plugin index add`, and its
    /// signature is checked with the key given there. Nothing of a plugin is ever
    /// executed: it is a schema this engine validates manifests with.
    Install {
        /// `<name>`, `<name>@<version>`, or the path of a plugin document.
        plugin: String,
        /// Look the name up in this index only.
        #[arg(long, value_name = "NAME", add = ArgValueCandidates::new(super::complete::plugin_sources))]
        index: Option<String>,
        /// Public key (PEM) that signed a local document; the signature is read from `<path>.sig`.
        #[arg(long, value_name = "PEM", conflicts_with_all = ["index", "allow_unsigned"])]
        key: Option<PathBuf>,
        /// Install a local document nobody signed.
        #[arg(long, conflicts_with = "index")]
        allow_unsigned: bool,
        /// Read a registry token from stdin, for this download only.
        #[arg(long, conflicts_with_all = ["key", "allow_unsigned"])]
        token_stdin: bool,
    },
    /// Publish a signed plugin document to an OCI registry.
    ///
    /// The signature is read from `<document>.sig` and checked before anything is
    /// sent. The engine never sees the private key. A version already there is
    /// never replaced by other content.
    Push {
        /// The path of the plugin document.
        document: String,
        /// Where the index is: `oci://<registry>/<path>`.
        location: String,
        /// Public key (PEM) the document was signed with.
        #[arg(long, value_name = "PEM")]
        key: PathBuf,
        /// Read a registry token from stdin, for this upload only.
        #[arg(long)]
        token_stdin: bool,
    },
    /// List the installed plugins, the Kinds they add, and any that is refused.
    Ls {
        /// Output format: `table` (default) or `json` (stable, for scripts).
        #[arg(short = 'o', long, value_enum, default_value_t)]
        output: OutputFormat,
    },
    /// Remove an installed plugin; its Kinds stop being known.
    Rm {
        /// The plugin's name.
        #[arg(add = ArgValueCandidates::new(super::complete::plugins))]
        name: String,
    },
    /// The indexes a plugin name is looked up in.
    Index {
        #[command(subcommand)]
        action: IndexCmd,
    },
}

#[derive(Subcommand)]
pub enum IndexCmd {
    /// Add an index, and the public key every plugin it lists must be signed with.
    ///
    /// Only `official`, the index of this project, is known without it.
    Add {
        /// What to call it here.
        name: String,
        /// The path or `https://` address of the index file, or `oci://<registry>/<path>`.
        location: String,
        /// Public key (PEM, ECDSA P-256) of whoever publishes the plugins.
        #[arg(long, value_name = "PEM")]
        key: PathBuf,
    },
    /// List the indexes and the fingerprint of each key.
    Ls {
        /// Output format: `table` (default) or `json` (stable, for scripts).
        #[arg(short = 'o', long, value_enum, default_value_t)]
        output: OutputFormat,
    },
    /// Remove an index. The plugins installed from it stay.
    Rm {
        /// The index's name.
        #[arg(add = ArgValueCandidates::new(super::complete::plugin_indexes))]
        name: String,
    },
}

/// `<root>/plugins/installed/<name>.json`. The document is kept as published,
/// because the digest and the signature are over its bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    document: String,
    digest: String,
    /// `None` only for a local document installed with `--allow-unsigned`.
    signed: Option<Signed>,
    source: String,
    installed_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Signed {
    signature: String,
    public_key: String,
}

/// `<root>/plugins/indexes/<name>.json`.
#[derive(Debug, Serialize, Deserialize)]
struct IndexRecord {
    location: String,
    public_key: String,
}

/// An installed plugin that passed every check.
struct Installed {
    record: Record,
    doc: PluginDocument,
}

fn plugins_dir(root: &Path) -> PathBuf {
    root.join("plugins").join("installed")
}

fn indexes_dir(root: &Path) -> PathBuf {
    root.join("plugins").join("indexes")
}

fn record_path(dir: &Path, name: &str) -> Result<PathBuf> {
    if !model::valid_label(name) {
        return Err(Error::Invalid(tf(
            "'{name}' is not a name: lowercase letters, digits and `-`",
            &[("name", &name.escape_debug().to_string())],
        )));
    }
    Ok(dir.join(format!("{name}.json")))
}

/// The names recorded in `dir`, sorted. A directory that does not exist is an
/// empty one; one that cannot be read is an error, never «none».
fn names_in(dir: &Path) -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let file = entry?.file_name();
        let name = file.to_str().and_then(|f| f.strip_suffix(".json"));
        names.extend(name.filter(|n| model::valid_label(n)).map(str::to_string));
    }
    names.sort();
    Ok(names)
}

pub(super) fn installed_names(root: &Path) -> Vec<String> {
    names_in(&plugins_dir(root)).unwrap_or_default()
}

pub(super) fn index_names(root: &Path) -> Vec<String> {
    names_in(&indexes_dir(root)).unwrap_or_default()
}

pub(super) fn source_names(root: &Path) -> Vec<String> {
    let mut names = index_names(root);
    names.push(BUILT_IN_INDEX.into());
    names
}

fn save<T: Serialize>(path: &Path, record: &T) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(record)?;
    Ok(delonix_state::write_atomic_mode(path, &bytes, Some(0o600))?)
}

/// One writer at a time: the checks against what is installed and the write
/// that follows them are one step.
fn lock(root: &Path) -> Result<delonix_state::PathLock> {
    Ok(delonix_state::PathLock::acquire(
        &root.join("plugins").join("lock"),
    )?)
}

fn refused(name: &str, why: &str) -> Error {
    Error::Invalid(tf(
        "plugin '{name}' refused: {why}",
        &[("name", name), ("why", why)],
    ))
}

/// Who already answers to `token` in this engine: a Kind, an alias, a plural, a
/// short name, or a name that was removed and still has its own message.
fn engine_owns(token: &str) -> bool {
    let is = |name: &str| name.eq_ignore_ascii_case(token);
    is("codes")
        || super::kinds::all().any(|f| is(f.kind) || is(f.plural) || f.short.iter().any(|s| is(s)))
        || super::manifest::KIND_ALIASES.iter().any(|(a, _)| is(a))
        || super::manifest::REMOVED_KINDS.iter().any(|(r, ..)| is(r))
}

/// Every check that does not depend on where the document came from: digest,
/// signature, content, engine version, and names nobody else has. Run on
/// install and again on every load.
fn check(name: &str, record: &Record, others: &[Installed]) -> Result<PluginDocument> {
    let bytes = record.document.as_bytes();
    if format!("sha256:{}", delonix_oci::sha256_hex(bytes)) != record.digest {
        return Err(refused(
            name,
            t("its content does not match its digest — it was changed or damaged"),
        ));
    }
    if let Some(s) = &record.signed {
        if !delonix_oci::verify_blob(&s.public_key, bytes, &s.signature)? {
            return Err(refused(
                name,
                t("its signature does not verify with the trusted key"),
            ));
        }
    }
    let doc = PluginDocument::parse(bytes).map_err(|why| refused(name, &why))?;
    if doc.name != name {
        return Err(refused(
            name,
            &tf(
                "the document is of the plugin '{other}'",
                &[("other", &doc.name)],
            ),
        ));
    }
    if !doc.accepts_engine(ENGINE) {
        return Err(refused(
            name,
            &tf(
                "version {version} needs an engine {range}, and this one is {engine}",
                &[
                    ("version", &doc.version),
                    ("range", &doc.engine_range()),
                    ("engine", ENGINE),
                ],
            ),
        ));
    }
    for kind in &doc.kinds {
        for token in kind.names() {
            if engine_owns(token) {
                return Err(refused(
                    name,
                    &tf(
                        "the name '{token}' belongs to a Kind of this engine",
                        &[("token", token)],
                    ),
                ));
            }
            let taken = others
                .iter()
                .find(|o| o.doc.name != name && o.doc.kinds.iter().any(|k| k.answers_to(token)));
            if let Some(other) = taken {
                return Err(refused(
                    name,
                    &tf(
                        "the name '{token}' is already used by the plugin '{other}'",
                        &[("token", token), ("other", &other.doc.name)],
                    ),
                ));
            }
        }
    }
    Ok(doc)
}

fn read_record(path: &Path, name: &str) -> Result<Record> {
    serde_json::from_slice(&std::fs::read(path)?).map_err(|e| {
        refused(
            name,
            &tf("its record is unreadable: {e}", &[("e", &e.to_string())]),
        )
    })
}

/// A plugin that is there and not used: its name, and why.
type Refused = (String, Error);

/// The installed plugins, and the ones that are there and refused with why. A
/// refused one adds no Kind, and never hides: every reader reports it.
fn load_all(root: &Path) -> Result<(Vec<Installed>, Vec<Refused>)> {
    let dir = plugins_dir(root);
    let (mut good, mut bad) = (Vec::new(), Vec::new());
    for name in names_in(&dir)? {
        let loaded = read_record(&dir.join(format!("{name}.json")), &name)
            .and_then(|record| check(&name, &record, &good).map(|doc| Installed { record, doc }));
        match loaded {
            Ok(plugin) => good.push(plugin),
            Err(e) => bad.push((name, e)),
        }
    }
    Ok((good, bad))
}

/// A Kind a plugin adds, for `api-resources` and `explain`.
pub(crate) struct Provided {
    pub plugin: String,
    pub version: String,
    pub kind: PluginKind,
}

/// Every Kind the installed plugins add. A refused plugin is a warning here:
/// the engine's own Kinds do not depend on it.
pub(crate) fn provided(root: &Path) -> Result<Vec<Provided>> {
    let (good, bad) = load_all(root)?;
    for (_, e) in &bad {
        output::warn(&e.to_string());
    }
    Ok(good
        .into_iter()
        .flat_map(|p| {
            let (plugin, version) = (p.doc.name, p.doc.version);
            p.doc.kinds.into_iter().map(move |kind| Provided {
                plugin: plugin.clone(),
                version: version.clone(),
                kind,
            })
        })
        .collect())
}

/// The plugin Kind a token names, once per version it has and in the order its
/// author wrote them. Empty for a name of the engine's, and for one nobody has.
pub(crate) fn find_kind(root: &Path, token: &str) -> Result<Vec<Provided>> {
    if engine_owns(token) {
        return Ok(Vec::new());
    }
    let mut found = provided(root)?;
    found.retain(|p| p.kind.answers_to(token));
    Ok(found)
}

/// Whether a document belongs to a plugin's group, and so not to this engine.
pub(crate) fn is_foreign(doc: &ManifestDoc) -> bool {
    model::foreign_group(&doc.api_version).is_some()
}

/// Checks a document whose `apiVersion` is outside `delonix.io` against the
/// plugin that declares it. No plugin, or a spec that does not fit, is an error.
pub(crate) fn check_document(root: &Path, doc: &ManifestDoc) -> Result<()> {
    let group = model::foreign_group(&doc.api_version).unwrap_or_default();
    let (good, bad) = load_all(root)?;
    let kinds = || {
        good.iter()
            .flat_map(|p| p.doc.kinds.iter().map(move |k| (p, k)))
    };
    let Some((_, kind)) =
        kinds().find(|(_, k)| k.kind == doc.kind && k.api_version == doc.api_version)
    else {
        let of_group: Vec<String> = kinds()
            .filter(|(_, k)| model::foreign_group(&k.api_version) == Some(group))
            .map(|(p, k)| {
                format!(
                    "{} {} ({} {})",
                    k.api_version, k.kind, p.doc.name, p.doc.version
                )
            })
            .collect();
        // A plugin that is there and refused is a likelier cause than one that
        // was never installed, and its own reason says which.
        for (_, e) in &bad {
            output::warn(&e.to_string());
        }
        let known = of_group.join(", ");
        return Err(Error::Invalid(if of_group.is_empty() {
            tf(
                "{kind} '{name}': no installed plugin provides `{group}` — this Kind is not part of the engine; install the plugin of whoever publishes it (`delonix plugin install <name>`, and `delonix plugin ls` for what is here)",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("group", group),
                ],
            )
        } else {
            tf(
                "{kind} '{name}': no installed plugin provides `kind: {kind}` with apiVersion '{version}' — for `{group}` there is: {known}",
                &[
                    ("kind", &doc.kind),
                    ("name", &doc.metadata.name),
                    ("version", &doc.api_version),
                    ("group", group),
                    ("known", &known),
                ],
            )
        }));
    };
    let spec = serde_json::to_value(&doc.spec).map_err(|e| Error::Invalid(e.to_string()))?;
    let problems = model::validate(&kind.schema, &spec);
    if problems.is_empty() {
        return Ok(());
    }
    Err(Error::Invalid(tf(
        "{kind} '{name}': {problems}",
        &[
            ("kind", &doc.kind),
            ("name", &doc.metadata.name),
            ("problems", &problems.join("; ")),
        ],
    )))
}

/// What every command that ACTS on a manifest meets (ADR-0159 D5): a plugin's
/// Kind is validated here and created by nobody here, so the whole file is
/// refused before anything of it is touched.
pub(crate) fn refuse(docs: &[ManifestDoc], label: &str) -> Result<()> {
    let Some(doc) = docs.iter().find(|d| is_foreign(d)) else {
        return Ok(());
    };
    Err(Error::Invalid(tf(
        "{path}: nothing was done — {kind} '{name}' ({version}) comes from a plugin, and this engine only validates it: it does not create it on a node. Use the tool of whoever publishes the plugin, and keep it out of the files this node applies",
        &[
            ("path", label),
            ("kind", &doc.kind),
            ("name", &doc.metadata.name),
            ("version", &doc.api_version),
        ],
    )))
}

/// The line `validate` adds, so that its OK is not read as «this will apply».
pub(crate) fn note_not_applied(docs: &[ManifestDoc]) {
    let n = docs.iter().filter(|d| is_foreign(d)).count();
    if n > 0 {
        output::info(&tf(
            "{n} document(s) are of a plugin's Kind: valid, and not something this node applies",
            &[("n", &n.to_string())],
        ));
    }
}

/// Reads a small file from a path or an `https://` address.
fn fetch(location: &str) -> Result<Vec<u8>> {
    // One byte over the limit, so that the parser is the one that refuses it.
    let max = model::MAX_BYTES as u64 + 1;
    if location.starts_with("https://") {
        return Ok(delonix_oci::http_get_at_most(location, max)?);
    }
    use std::io::Read;
    let read = || {
        let mut bytes = Vec::new();
        std::fs::File::open(location)?
            .take(max)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read().map_err(|e: std::io::Error| {
        Error::Invalid(tf(
            "cannot read {path}: {e}",
            &[("path", location), ("e", &e.to_string())],
        ))
    })
}

/// Where a document of the index at `location` is: next to it.
fn beside(location: &str, document: &str) -> String {
    match location.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{document}"),
        None => document.to_string(),
    }
}

/// An index with what it says it has.
enum Listing {
    /// A file: every plugin and version it lists.
    File(PluginIndex),
    /// A repository of a registry: the versions of the one plugin asked about.
    Oci(Vec<String>),
}

fn index_record(root: &Path, name: &str) -> Result<IndexRecord> {
    if name == BUILT_IN_INDEX {
        return Ok(IndexRecord {
            location: BUILT_IN_INDEX_LOCATION.into(),
            public_key: BUILT_IN_INDEX_KEY.into(),
        });
    }
    let path = record_path(&indexes_dir(root), name)?;
    let bytes = std::fs::read(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Error::NotFound(format!("plugin index {name}")),
        _ => e.into(),
    })?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// The registry client of one plugin's repository.
fn repository(
    root: &Path,
    base: &str,
    plugin: &str,
    token: Option<&str>,
) -> Result<delonix_oci::registry::RegistryClient> {
    let client = delonix_oci::registry::registry_client_at(root, &format!("{base}/{plugin}"))?;
    Ok(match token {
        Some(token) => client.with_token(token),
        None => client,
    })
}

/// Whether the index has this plugin, and what of it. A registry that will not
/// say is an error and not a «no»: going on to the next index would let another
/// publisher answer for a private name.
fn listing(
    root: &Path,
    record: &IndexRecord,
    plugin: &str,
    token: Option<&str>,
) -> Result<Option<Listing>> {
    let Some(base) = model::oci_index(&record.location) else {
        let index = parse_index(&record.location)?;
        return Ok(index
            .pick(plugin, None)
            .is_some()
            .then_some(Listing::File(index)));
    };
    let mut versions = repository(root, base, plugin, token)?.list_tags()?;
    versions.retain(|v| model::parse_version(v).is_some());
    versions.sort_by_key(|v| model::parse_version(v));
    Ok((!versions.is_empty()).then_some(Listing::Oci(versions)))
}

/// One version of a plugin, as the index has it: the version it is listed as,
/// and the record that would be kept. `None` when it has no such version.
fn listed(
    root: &Path,
    index: IndexRecord,
    listing: &Listing,
    plugin: &str,
    version: Option<&str>,
    token: Option<&str>,
) -> Result<Option<(String, Record)>> {
    let (listed, document, digest, signature, source) = match listing {
        Listing::File(file) => {
            let Some(entry) = file.pick(plugin, version) else {
                return Ok(None);
            };
            let source = beside(&index.location, &entry.document);
            (
                entry.version.clone(),
                fetch(&source)?,
                entry.digest.clone(),
                entry.signature.clone(),
                source,
            )
        }
        Listing::Oci(versions) => {
            let found = match version {
                Some(v) => versions.iter().find(|have| *have == v),
                None => versions.last(),
            };
            let (Some(found), Some(base)) = (found, model::oci_index(&index.location)) else {
                return Ok(None);
            };
            let (document, notes) = repository(root, base, plugin, token)?.small_artifact(
                found,
                MEDIA_TYPE,
                model::MAX_BYTES as u64,
            )?;
            let digest = format!("sha256:{}", delonix_oci::sha256_hex(&document));
            let signature = notes.get(SIGNATURE_ANNOTATION).cloned().unwrap_or_default();
            let source = format!("oci://{base}/{plugin}:{found}");
            (found.clone(), document, digest, signature, source)
        }
    };
    let record = Record {
        document: into_text(plugin, document)?,
        digest,
        signed: Some(Signed {
            signature,
            public_key: index.public_key,
        }),
        source,
        installed_unix: delonix_node::now_unix(),
    };
    Ok(Some((listed, record)))
}

fn parse_index(location: &str) -> Result<PluginIndex> {
    PluginIndex::parse(&fetch(location)?).map_err(|why| {
        Error::Invalid(tf(
            "the plugin index at {location} is not usable: {why}",
            &[("location", location), ("why", &why)],
        ))
    })
}

fn into_text(name: &str, bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| refused(name, t("the document is not UTF-8 text")))
}

/// Resolves a name through the indexes and fetches the document it points at.
/// The operator's come first, and the official one only when none of them has
/// the name.
fn from_index(
    root: &Path,
    wanted: &str,
    only: Option<&str>,
    token: Option<&str>,
) -> Result<(String, Record)> {
    let (name, version) = match wanted.split_once('@') {
        Some((n, v)) => (n, Some(v)),
        None => (wanted, None),
    };
    record_path(&plugins_dir(root), name)?;
    let mut indexes = match only {
        Some(one) => vec![one.to_string()],
        None => names_in(&indexes_dir(root))?,
    };
    let look = |index_name: &str| -> Result<Option<(String, IndexRecord, Listing)>> {
        let record = index_record(root, index_name)?;
        let found = listing(root, &record, name, token)?;
        Ok(found.map(|l| (index_name.to_string(), record, l)))
    };
    let mut found = Vec::new();
    for index_name in &indexes {
        found.extend(look(index_name)?);
    }
    if found.is_empty() && only.is_none() {
        indexes.push(BUILT_IN_INDEX.to_string());
        found.extend(look(BUILT_IN_INDEX)?);
    }
    let (index_name, index, listing) = match found.len() {
        0 => {
            return Err(Error::NotFound(tf(
                "plugin '{name}' in the index(es) {indexes}",
                &[("name", name), ("indexes", &indexes.join(", "))],
            )))
        }
        1 => found.remove(0),
        _ => {
            let names: Vec<&str> = found.iter().map(|(n, ..)| n.as_str()).collect();
            return Err(Error::Conflict(tf(
                "the plugin '{name}' is in more than one index ({indexes}) — say which with --index",
                &[("name", name), ("indexes", &names.join(", "))],
            )));
        }
    };
    let Some((listed, record)) = listed(root, index, &listing, name, version, token)? else {
        return Err(Error::NotFound(tf(
            "version '{version}' of the plugin '{name}' in the index {index}",
            &[
                ("version", version.unwrap_or_default()),
                ("name", name),
                ("index", &index_name),
            ],
        )));
    };
    // The document's own version is the signed one: an index that lists an old
    // document under a new number must not be believed.
    let doc = check(name, &record, &[])?;
    if doc.version != listed {
        return Err(refused(
            name,
            &tf(
                "the index lists it as version {listed}, and the document is version {version}",
                &[("listed", &listed), ("version", &doc.version)],
            ),
        ));
    }
    Ok((name.to_string(), record))
}

/// A token from stdin, never from the command line, where `ps` would show it.
fn token_from_stdin() -> Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::io::stdin().take(64 * 1024).read_to_string(&mut text)?;
    let token = text.trim();
    if token.is_empty() {
        return Err(Error::Invalid(t("stdin has no token").into()));
    }
    Ok(token.to_string())
}

/// The GitHub login of `gh`, when this machine has one and the operator agrees
/// to use it for this download. Asked only at a terminal.
fn offer_gh_login() -> Option<String> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return None;
    }
    let token = gh_token()?;
    eprint!(
        "{} ",
        t("The registry does not show it without a login. Use your GitHub login (gh) for this download? [y/N]")
    );
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).ok()?;
    matches!(
        answer.trim().to_lowercase().as_str(),
        "y" | "yes" | "s" | "sim"
    )
    .then_some(token)
}

fn gh_token() -> Option<String> {
    let out = std::process::Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    let token = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!token.is_empty()).then_some(token)
}

/// The registry's «it does not exist, or it is private»: the one failure a login
/// may solve.
fn needs_login(e: &Error) -> bool {
    e.number() == 4402
}

/// [`from_index`], asking for a login when that is what is missing.
fn from_index_or_login(
    root: &Path,
    plugin: &str,
    index: Option<&str>,
    token: Option<&str>,
) -> Result<(String, Record)> {
    let first = from_index(root, plugin, index, token);
    let Err(e) = &first else { return first };
    if !needs_login(e) {
        return first;
    }
    let second = match token {
        Some(_) => first,
        None => match offer_gh_login() {
            Some(token) => from_index(root, plugin, index, Some(&token)),
            None => first,
        },
    };
    second.inspect_err(|e| {
        if !needs_login(e) {
            return;
        }
        output::info(&tf(
            "if it is private, give a login that can read it: `gh auth token | delonix plugin install {plugin} --token-stdin`. The GitHub login needs the permission to read packages: `gh auth refresh -h github.com -s read:packages`",
            &[("plugin", plugin)],
        ));
    })
}

/// Reads a local document, with its signature or with the word that there is none.
fn from_file(path: &str, key: Option<&Path>, allow_unsigned: bool) -> Result<(String, Record)> {
    let document = into_text(path, fetch(path)?)?;
    let signed = match key {
        Some(key) => Some(Signed {
            signature: into_text(path, fetch(&format!("{path}.sig"))?)?,
            public_key: super::util::read_verify_key("--key", key)?,
        }),
        None if allow_unsigned => None,
        None => {
            return Err(refused(
                path,
                t("a local document needs --key <public-key.pem>, or --allow-unsigned"),
            ))
        }
    };
    let name = PluginDocument::parse(document.as_bytes())
        .map_err(|why| refused(path, &why))?
        .name;
    let record = Record {
        digest: format!("sha256:{}", delonix_oci::sha256_hex(document.as_bytes())),
        document,
        signed,
        source: std::fs::canonicalize(path)?.display().to_string(),
        installed_unix: delonix_node::now_unix(),
    };
    Ok((name, record))
}

/// What changes hands silently on an upgrade and must not: the publisher's key,
/// the content of a version, and the direction. `named` is a version the caller
/// wrote, which is what makes going back a decision.
fn check_upgrade(
    name: &str,
    old: &Installed,
    new: &Record,
    doc: &PluginDocument,
    named: bool,
) -> Result<()> {
    let print = |s: &Option<Signed>| {
        s.as_ref()
            .map(|s| delonix_oci::public_key_fingerprint(&s.public_key))
            .transpose()
    };
    let (before, after) = (print(&old.record.signed)?, print(&new.signed)?);
    let why = if before.is_some() && before != after {
        t("the installed version was signed with another key")
    } else if old.doc.version == doc.version && old.record.digest != new.digest {
        t("the same version is installed with another content")
    } else if !named && model::parse_version(&doc.version) < model::parse_version(&old.doc.version)
    {
        t("a newer version is installed — name the older one with `<name>@<version>` to go back")
    } else {
        return Ok(());
    };
    Err(Error::Conflict(tf(
        "plugin '{name}': {why} (`delonix plugin rm {name}` first, if this is intended)",
        &[("name", name), ("why", why)],
    )))
}

fn install(
    root: &Path,
    plugin: &str,
    index: Option<&str>,
    key: Option<&Path>,
    allow_unsigned: bool,
    token: Option<&str>,
) -> Result<()> {
    let local = plugin.contains('/') || plugin.ends_with(".json");
    if !local && (key.is_some() || allow_unsigned) {
        return Err(Error::Invalid(
            t("--key and --allow-unsigned are for a local document; a name is checked with the key of its index").into(),
        ));
    }
    let (name, record) = if local {
        from_file(plugin, key, allow_unsigned)?
    } else {
        from_index_or_login(root, plugin, index, token)?
    };
    let _lock = lock(root)?;
    let (good, bad) = load_all(root)?;
    let doc = check(&name, &record, &good)?;
    if let Some(old) = good.iter().find(|p| p.doc.name == name) {
        check_upgrade(&name, old, &record, &doc, local || plugin.contains('@'))?;
    } else if bad.iter().any(|(n, _)| *n == name) {
        // Its key can no longer be compared with the new one.
        return Err(Error::Conflict(tf(
            "plugin '{name}' is installed and refused (see `delonix plugin ls`) — remove it first: `delonix plugin rm {name}`",
            &[("name", &name)],
        )));
    }
    if record.signed.is_none() {
        output::warn(&tf(
            "plugin '{name}' is not signed: nothing says who wrote it",
            &[("name", &name)],
        ));
    }
    save(&record_path(&plugins_dir(root), &name)?, &record)?;
    let kinds: Vec<String> = doc
        .kinds
        .iter()
        .map(|k| format!("{} ({})", k.kind, k.api_version))
        .collect();
    println!(
        "{}",
        tf(
            "plugin '{name}' {version} installed — it adds: {kinds}",
            &[
                ("name", &name),
                ("version", &doc.version),
                ("kinds", &kinds.join(", ")),
            ],
        )
    );
    Ok(())
}

/// Publishes a signed document as `<location>/<name>:<version>`.
fn push(root: &Path, path: &str, location: &str, key: &Path, token: Option<&str>) -> Result<()> {
    let Some(base) = model::oci_index(location) else {
        return Err(Error::Invalid(tf(
            "'{location}': a plugin is published to oci://<registry>/<path>, with no tag",
            &[("location", location)],
        )));
    };
    let (name, record) = from_file(path, Some(key), false)?;
    let bytes = record.document.as_bytes();
    let doc = PluginDocument::parse(bytes).map_err(|why| refused(&name, &why))?;
    let Some(signed) = &record.signed else {
        return Err(Error::Invalid(t("the document is not signed").into()));
    };
    if !delonix_oci::verify_blob(&signed.public_key, bytes, &signed.signature)? {
        return Err(refused(
            &name,
            t("its signature does not verify with the trusted key"),
        ));
    }
    let mut repo = repository(root, base, &name, token)?;
    let target = format!("oci://{base}/{name}:{}", doc.version);
    match repo.small_artifact(&doc.version, MEDIA_TYPE, model::MAX_BYTES as u64) {
        Ok((there, _)) if there == bytes => {
            println!(
                "{}",
                tf("{target} is already there", &[("target", &target)])
            );
            return Ok(());
        }
        Ok(_) => {
            return Err(Error::Conflict(tf(
                "{target} is there with other content — raise `version` in the document",
                &[("target", &target)],
            )))
        }
        // A repository that is new, or that this login may write and not read:
        // the upload is what answers.
        Err(e) if e.is_not_found() => {}
        Err(e) => return Err(e.into()),
    }
    let notes = std::collections::BTreeMap::from([(
        SIGNATURE_ANNOTATION.to_string(),
        signed.signature.trim().to_string(),
    )]);
    repo.push_signature(&doc.version, MEDIA_TYPE, bytes, &notes)?;
    println!("{}", tf("{target} published", &[("target", &target)]));
    Ok(())
}

/// A row of `plugin ls`. The JSON fields are the stable half (ADR-0005).
#[derive(Serialize)]
struct PluginRow {
    name: String,
    version: Option<String>,
    kinds: Vec<String>,
    /// The fingerprint of the key that signed it, `null` when nobody did.
    signed_by: Option<String>,
    digest: Option<String>,
    source: Option<String>,
    installed_unix: Option<u64>,
    /// Why it is not used, or `null`.
    refused: Option<String>,
}

fn rows(root: &Path) -> Result<Vec<PluginRow>> {
    let (good, bad) = load_all(root)?;
    let mut rows = Vec::new();
    for p in good {
        let signed_by = match &p.record.signed {
            Some(s) => Some(delonix_oci::public_key_fingerprint(&s.public_key)?),
            None => None,
        };
        rows.push(PluginRow {
            name: p.doc.name,
            version: Some(p.doc.version),
            kinds: p
                .doc
                .kinds
                .iter()
                .map(|k| format!("{} {}", k.api_version, k.kind))
                .collect(),
            signed_by,
            digest: Some(p.record.digest),
            source: Some(p.record.source),
            installed_unix: Some(p.record.installed_unix),
            refused: None,
        });
    }
    rows.extend(bad.into_iter().map(|(name, e)| PluginRow {
        name,
        version: None,
        kinds: Vec::new(),
        signed_by: None,
        digest: None,
        source: None,
        installed_unix: None,
        refused: Some(e.to_string()),
    }));
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

fn ls(root: &Path, output: OutputFormat) -> Result<()> {
    let rows = rows(root)?;
    if matches!(
        super::config::resolve_output(root, output),
        OutputFormat::Json
    ) {
        return output::print_json(&rows);
    }
    let mut table = output::Table::new(&["NAME", "VERSION", "KINDS", "SIGNED BY", "STATUS"]);
    let dash = || "-".to_string();
    for r in rows {
        table.row(vec![
            r.name,
            r.version.unwrap_or_else(dash),
            r.kinds.join(", "),
            match (&r.refused, r.signed_by) {
                (Some(_), _) => dash(),
                (None, Some(key)) => key,
                (None, None) => t("nobody").to_string(),
            },
            r.refused.unwrap_or_else(|| t("ready").to_string()),
        ]);
    }
    table.print();
    Ok(())
}

fn remove(path: &Path, what: &str) -> Result<()> {
    std::fs::remove_file(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Error::NotFound(what.to_string()),
        _ => e.into(),
    })
}

#[derive(Serialize)]
struct IndexRow {
    name: String,
    location: String,
    key: String,
}

fn index(root: &Path, action: IndexCmd) -> Result<()> {
    let dir = indexes_dir(root);
    match action {
        IndexCmd::Add {
            name,
            location,
            key,
        } => {
            let path = record_path(&dir, &name)?;
            if name == BUILT_IN_INDEX {
                return Err(Error::Conflict(
                    t("the index 'official' is this project's own, and is always there").into(),
                ));
            }
            let public_key = super::util::read_verify_key("--key", &key)?;
            let print = delonix_oci::public_key_fingerprint(&public_key)?;
            let location = if location.starts_with("https://") {
                // The documents are found by replacing the last segment.
                if location.contains(['?', '#']) {
                    return Err(Error::Invalid(
                        t("the address of an index has no `?` or `#`").into(),
                    ));
                }
                location
            } else if model::oci_index(&location).is_some() {
                location
            } else if location.contains("://") {
                return Err(Error::Invalid(tf(
                    "'{location}': an index is a local path, an https:// address, or oci://<registry>/<path>",
                    &[("location", &location)],
                )));
            } else {
                std::fs::canonicalize(&location)
                    .map_err(|e| {
                        Error::Invalid(tf(
                            "cannot read {path}: {e}",
                            &[("path", &location), ("e", &e.to_string())],
                        ))
                    })?
                    .display()
                    .to_string()
            };
            // A registry is asked about one plugin at a time: it has no list to
            // read here, and a private one would refuse before anyone needs it.
            let listed = match model::oci_index(&location) {
                Some(_) => None,
                None => Some(parse_index(&location)?.plugins.len()),
            };
            let _lock = lock(root)?;
            if path.exists() {
                return Err(Error::Conflict(tf(
                    "the plugin index '{name}' exists — `delonix plugin index rm {name}` first, to change its address or key",
                    &[("name", &name)],
                )));
            }
            save(
                &path,
                &IndexRecord {
                    location,
                    public_key,
                },
            )?;
            println!(
                "{}",
                match listed {
                    Some(n) => tf(
                        "index '{name}' added: {n} plugin(s), trusted key {key}",
                        &[("name", &name), ("n", &n.to_string()), ("key", &print)],
                    ),
                    None => tf(
                        "index '{name}' added: trusted key {key}",
                        &[("name", &name), ("key", &print)],
                    ),
                }
            );
            Ok(())
        }
        IndexCmd::Ls { output } => {
            let mut rows = Vec::new();
            for name in names_in(&dir)?
                .into_iter()
                .chain([BUILT_IN_INDEX.to_string()])
            {
                let record = index_record(root, &name)?;
                rows.push(IndexRow {
                    name,
                    key: delonix_oci::public_key_fingerprint(&record.public_key)?,
                    location: record.location,
                });
            }
            if matches!(
                super::config::resolve_output(root, output),
                OutputFormat::Json
            ) {
                return output::print_json(&rows);
            }
            let mut table = output::Table::new(&["NAME", "LOCATION", "KEY"]);
            for r in rows {
                table.row(vec![r.name, r.location, r.key]);
            }
            table.print();
            Ok(())
        }
        IndexCmd::Rm { name } => {
            let path = record_path(&dir, &name)?;
            let _lock = lock(root)?;
            remove(&path, &format!("plugin index {name}"))?;
            println!("{}", tf("index '{name}' removed", &[("name", &name)]));
            Ok(())
        }
    }
}

pub fn run(action: PluginCmd) -> Result<()> {
    let root = super::util::state_root();
    match action {
        PluginCmd::Install {
            plugin,
            index,
            key,
            allow_unsigned,
            token_stdin,
        } => {
            let token = token_stdin.then(token_from_stdin).transpose()?;
            install(
                &root,
                &plugin,
                index.as_deref(),
                key.as_deref(),
                allow_unsigned,
                token.as_deref(),
            )
        }
        PluginCmd::Push {
            document,
            location,
            key,
            token_stdin,
        } => {
            let token = token_stdin.then(token_from_stdin).transpose()?;
            push(&root, &document, &location, &key, token.as_deref())
        }
        PluginCmd::Ls { output } => ls(&root, output),
        PluginCmd::Rm { name } => {
            let path = record_path(&plugins_dir(&root), &name)?;
            let _lock = lock(&root)?;
            remove(&path, &format!("plugin {name}"))?;
            println!("{}", tf("plugin '{name}' removed", &[("name", &name)]));
            Ok(())
        }
        PluginCmd::Index { action } => self::index(&root, action),
    }
}

#[cfg(test)]
#[path = "plugin/tests.rs"]
mod tests;
