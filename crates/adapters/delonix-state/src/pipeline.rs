//! Pipeline records under `<root>/pipelines` — ADR-0137 F1.
//!
//! Modelled on [`crate::config`], with one difference that is the whole reason
//! this is a module and not a reuse: a Pipeline is **namespaced**
//! (`Namespaced::Always` in the Kind table), so a record is keyed by
//! `<namespace>.<name>` and two namespaces may each hold a `web`. That is the
//! same spelling the GitOps units already use
//! (`delonix-gitops-<namespace>.<name>.timer`), so an operator reading
//! `<root>/pipelines` sees the names they already know from `systemctl`.
//!
//! The **run history is not here**. ADR-0137 D7 puts it at
//! `<root>/pipelines/<ns>.<name>/runs/<run-id>.json`, append-only, trimmed by a
//! count of runs; F1 writes no runs, so nothing creates that directory yet. The
//! record file and the runs directory can coexist because the file is
//! `<ns>.<name>.json` and the directory is `<ns>.<name>` — [`list`] skips
//! anything that is not a `.json` file, which is the same defect the prune
//! sweep had to be taught (#1397, the registry files beside the containers).
//!
//! [`list`]: PipelineStore::list

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// One Pipeline, as the node holds it.
///
/// `spec` is the document's spec verbatim. F1 validates it and stores it; F2
/// reads the steps back from these same bytes rather than parsing the manifest a
/// second time, so the executor can never run a graph F1 did not approve.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipelineRecord {
    pub namespace: String,
    pub name: String,
    /// `serde_json::Value` and not a YAML value: the record IS JSON on disk, and
    /// `delonix-state` carries no `serde_yaml` dependency — an adapter crate
    /// growing one for a field it only stores would be the dependency creep the
    /// engine's crate rules exist to refuse. `cmd::pipeline` converts once, on
    /// the way in.
    pub spec: serde_json::Value,
    /// The step names, in document order — denormalized out of `spec` so that
    /// `get pipelines` and the reconciler's `actual()` never have to parse a
    /// spec to print a count.
    #[serde(default)]
    pub steps: Vec<String>,
    /// `attached` or `native`.
    pub mode: String,
    /// The `GitOpsSource` this pipeline proposes to (ADR-0137 D1).
    #[serde(default)]
    pub propose_to: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    pub updated_unix: u64,
}

/// Pipeline store under `<root>/pipelines`.
pub struct PipelineStore {
    root: PathBuf,
}

impl PipelineStore {
    /// Opens (creating) the store. `base` = `$DELONIX_ROOT`.
    ///
    /// 0755, like the config store and unlike the secret store's 0700: a
    /// Pipeline carries no secret of its own — every credential in it is a NAME
    /// of a `kind: Secret` (ADR-0137 D5), which is the property that lets the
    /// directory be readable.
    pub fn open(base: impl Into<PathBuf>) -> Result<Self> {
        let base = base.into();
        let root = base.join("pipelines");
        fs::create_dir_all(&root)?;
        let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o755));
        Ok(Self { root })
    }

    /// Opens an existing store without creating anything: `None` when this node
    /// has no `pipelines` directory, so no pipeline was ever stored.
    pub fn open_existing(base: impl Into<PathBuf>) -> Result<Option<Self>> {
        let root = base.into().join("pipelines");
        Ok(root.is_dir().then_some(Self { root }))
    }

    /// `<namespace>.<name>` — the record key, and the same spelling the GitOps
    /// timer units use.
    fn key(namespace: &str, name: &str) -> String {
        format!("{namespace}.{name}")
    }

    fn path(&self, namespace: &str, name: &str) -> PathBuf {
        self.root
            .join(format!("{}.json", Self::key(namespace, name)))
    }

    /// Persists a record (atomic write + chmod 0644).
    pub fn save(&self, p: &PipelineRecord) -> Result<()> {
        if !valid_segment(&p.name) || !valid_segment(&p.namespace) {
            return Err(Error::InvalidPipelineName(format!(
                "{}/{}",
                p.namespace, p.name
            )));
        }
        crate::write_atomic_mode(
            &self.path(&p.namespace, &p.name),
            &serde_json::to_vec(p)?,
            Some(0o644),
        )
    }

    /// Reads one record.
    pub fn load(&self, namespace: &str, name: &str) -> Result<PipelineRecord> {
        let path = self.path(namespace, name);
        let raw =
            fs::read(&path).map_err(|_| Error::NoSuchPipeline(format!("{namespace}/{name}")))?;
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Every record, by key. A file that does not parse is SKIPPED rather than
    /// failing the listing: one unreadable record must not make `get pipelines`
    /// answer "none", which is the shape of the false negative the image store's
    /// `(unreadable)` bug had (#1237).
    pub fn list(&self) -> Vec<PipelineRecord> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut out: Vec<PipelineRecord> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| fs::read(e.path()).ok())
            .filter_map(|raw| serde_json::from_slice(&raw).ok())
            .collect();
        out.sort_by(|a, b| {
            (a.namespace.as_str(), a.name.as_str()).cmp(&(b.namespace.as_str(), b.name.as_str()))
        });
        out
    }

    /// Removes one record. The run history directory of D7, when F2 starts
    /// writing one, comes down with it — which is exactly what `replace_loss:
    /// Always("the run history")` promises a `Replace` destroys.
    pub fn remove(&self, namespace: &str, name: &str) -> Result<()> {
        let path = self.path(namespace, name);
        if !path.exists() {
            return Err(Error::NoSuchPipeline(format!("{namespace}/{name}")));
        }
        fs::remove_file(&path)?;
        let runs = self.root.join(Self::key(namespace, name));
        if runs.is_dir() {
            let _ = fs::remove_dir_all(&runs);
        }
        Ok(())
    }
}

/// A name or a namespace segment: lowercase letters, digits and `-`, not empty,
/// and never containing the `.` that separates the two in the key — a name with
/// a dot in it would make `<ns>.<name>` ambiguous and let one namespace write
/// another's record.
fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(ns: &str, name: &str) -> PipelineRecord {
        PipelineRecord {
            namespace: ns.into(),
            name: name.into(),
            spec: serde_json::Value::Null,
            steps: vec!["test".into(), "build".into()],
            mode: "native".into(),
            propose_to: "GitOpsSource/production".into(),
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            updated_unix: 1,
        }
    }

    /// Two namespaces may each hold a `web`, which is the whole reason this
    /// store is keyed and the config store is not.
    #[test]
    fn two_namespaces_each_hold_their_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = PipelineStore::open(dir.path()).unwrap();
        store.save(&rec("production", "web")).unwrap();
        store.save(&rec("staging", "web")).unwrap();
        assert_eq!(store.list().len(), 2);
        assert_eq!(store.load("staging", "web").unwrap().namespace, "staging");
    }

    /// A dot in a name would make the key ambiguous: `a.b` + `c` and `a` +
    /// `b.c` would be the same file, so one namespace could write another's.
    #[test]
    fn a_dot_in_a_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = PipelineStore::open(dir.path()).unwrap();
        let mut bad = rec("production", "web.api");
        bad.name = "web.api".into();
        assert!(store.save(&bad).is_err());
    }

    /// The runs directory of D7 sits beside the record file and must not be read
    /// as a record — the defect the prune sweep had with the registry files.
    #[test]
    fn the_runs_directory_is_not_read_as_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = PipelineStore::open(dir.path()).unwrap();
        store.save(&rec("production", "web")).unwrap();
        fs::create_dir_all(dir.path().join("pipelines/production.web")).unwrap();
        assert_eq!(store.list().len(), 1, "the directory is not a record");
    }
}
