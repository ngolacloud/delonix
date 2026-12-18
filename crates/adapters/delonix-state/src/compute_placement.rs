//! ComputePlacement records under `<root>/placements` — ADR-0141 F1.
//!
//! Modelled on [`crate::config`] and **not** on [`crate::pipeline`], and the
//! difference is the Kind table's `Namespaced::Never`: a placement decision is
//! node-global. The namespace a Pod would be created in is a field of the
//! REQUEST (`destinations`), not of the decision — ADR-0141 D3's reasoning is
//! that a namespace on the decision itself would be a second answer to a
//! question the request already answers, free to disagree with it.
//!
//! **F2 stores the decision.** F1 wrote the declaration and the moment it was
//! written and nothing else; F2 adds [`ComputePlacementRecord::decision`], the
//! versioned evidence document of ADR-0141 D3's «in a table and in versioned
//! JSON». [`ComputePlacementRecord::decided_unix`] stays an `Option` and stays
//! `None` on a record written before F2: an absent decision must read as «not
//! evaluated», never as «evaluated and found nothing», which is the false
//! negative ADR-0141 D4 exists to keep out of the record. The expiry of the
//! latency evidence inside it is F3's.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// One ComputePlacement, as the node holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputePlacementRecord {
    pub name: String,
    /// The document's spec verbatim, as JSON (this crate carries no
    /// `serde_yaml` — `cmd::compute_placement` converts once, on the way in).
    /// F2 reads the policy back from these same bytes rather than parsing the
    /// manifest a second time, so it can never evaluate a policy F1 refused.
    pub spec: serde_json::Value,
    /// `Pod`, `VirtualMachine` or `Database` — denormalized out of `spec` so
    /// that `get computeplacements` never parses a spec to fill a column.
    pub target_kind: String,
    /// The manifest the target is read from, as written.
    #[serde(default)]
    pub target_ref: String,
    /// `LowestLatency`, `MatchBaseline`, `MostHeadroom` or `Balanced`.
    pub strategy: String,
    /// The destinations the operator authorized, in document order. ADR-0141
    /// D3: this is a copy of what the request named, never a registry — it is
    /// rewritten by every apply and is authority for nothing.
    #[serde(default)]
    pub destinations: Vec<String>,
    /// The figures of D6 as `plan` compares them, in one string
    /// (`margin=10%,inventoryMaxAge=120s,readTimeout=15s`). Stored because the
    /// reconciler's `actual` reads the RECORD and not the manifest: without it
    /// a changed operational margin would read as converged.
    #[serde(default)]
    pub headroom: Option<String>,
    /// `policy.residency` as one compared string (ADR-0141 F4a), here for the
    /// same reason `headroom` is: the reconciler's `actual` reads the RECORD,
    /// so a residency that is not in it would read as converged after the
    /// policy changed — and the workload would stay in the country the OLD
    /// policy allowed while `plan` reported nothing to do.
    #[serde(default)]
    pub residency: Option<String>,
    /// When a decision was last taken. **`None` in F1 and that is the point**:
    /// nothing has evaluated anything, and «not evaluated» must never be
    /// printed as «evaluated, no destination».
    #[serde(default)]
    pub decided_unix: Option<u64>,
    /// The evidence behind that decision: every destination with its verdict,
    /// every node with its own, and the figures the arithmetic used — the
    /// versioned JSON of ADR-0141 F2, carried as an opaque value because this
    /// crate holds the store and not the policy.
    ///
    /// This is the thing `replace_loss: Always("the measured evidence behind a
    /// past decision")` promises a `Replace` destroys (D9). In F1 the promise
    /// cost nothing because the field did not exist; from F2 it does.
    #[serde(default)]
    pub decision: Option<serde_json::Value>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    pub updated_unix: u64,
}

/// ComputePlacement store under `<root>/placements`.
pub struct ComputePlacementStore {
    root: PathBuf,
}

impl ComputePlacementStore {
    /// Opens (creating) the store. `base` = `$DELONIX_ROOT`.
    ///
    /// 0755, like the config and pipeline stores: a placement carries no secret
    /// of its own. Every credential it could reach is a NAME (ADR-0141 D3), and
    /// the evidence F2 will add is measurements, not values.
    pub fn open(base: impl Into<PathBuf>) -> Result<Self> {
        let base = base.into();
        let root = base.join("placements");
        fs::create_dir_all(&root)?;
        let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o755));
        Ok(Self { root })
    }

    /// Opens an existing store without creating anything.
    pub fn open_existing(base: impl Into<PathBuf>) -> Result<Option<Self>> {
        let root = base.into().join("placements");
        Ok(root.is_dir().then_some(Self { root }))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.json"))
    }

    /// Persists a record (atomic write + chmod 0644).
    pub fn save(&self, p: &ComputePlacementRecord) -> Result<()> {
        if !valid_name(&p.name) {
            return Err(Error::InvalidComputePlacementName(p.name.clone()));
        }
        crate::write_atomic_mode(&self.path(&p.name), &serde_json::to_vec(p)?, Some(0o644))
    }

    /// Reads one record.
    pub fn load(&self, name: &str) -> Result<ComputePlacementRecord> {
        if !valid_name(name) {
            return Err(Error::InvalidComputePlacementName(name.into()));
        }
        let raw = fs::read(self.path(name))
            .map_err(|_| Error::NoSuchComputePlacement(name.to_string()))?;
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Every record, by name. A file that does not parse is SKIPPED rather than
    /// failing the listing: one unreadable record must not make `get
    /// computeplacements` answer «none», which is the false negative the image
    /// store's `(unreadable)` bug had (#1237).
    pub fn list(&self) -> Vec<ComputePlacementRecord> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut out: Vec<ComputePlacementRecord> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| fs::read(e.path()).ok())
            .filter_map(|raw| serde_json::from_slice(&raw).ok())
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Removes one record.
    ///
    /// This is what `replace_loss: Always("the measured evidence behind a past
    /// decision")` promises a `Replace` destroys (ADR-0141 D9). In F1 there is
    /// no evidence yet, so the promise costs nothing — it is declared now
    /// because the Kind table requires the answer before the data exists, which
    /// is the only order in which the answer is honest.
    pub fn remove(&self, name: &str) -> Result<()> {
        if !valid_name(name) {
            return Err(Error::InvalidComputePlacementName(name.into()));
        }
        let path = self.path(name);
        if !path.exists() {
            return Err(Error::NoSuchComputePlacement(name.to_string()));
        }
        fs::remove_file(&path)?;
        Ok(())
    }
}

/// A record name: lowercase letters, digits and `-`, not empty, no `.` — a dot
/// would let `a.json` and `a` name the same file through the extension.
fn valid_name(s: &str) -> bool {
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

    fn rec(name: &str) -> ComputePlacementRecord {
        ComputePlacementRecord {
            name: name.into(),
            spec: serde_json::Value::Null,
            target_kind: "VirtualMachine".into(),
            target_ref: "./vm.yaml".into(),
            strategy: "LowestLatency".into(),
            destinations: vec!["prod-ao".into()],
            headroom: None,
            residency: None,
            decided_unix: None,
            decision: None,
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            updated_unix: 1,
        }
    }

    #[test]
    fn a_record_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = ComputePlacementStore::open(dir.path()).unwrap();
        store.save(&rec("erp-db")).unwrap();
        assert_eq!(store.load("erp-db").unwrap(), rec("erp-db"));
        assert_eq!(store.list().len(), 1);
    }

    /// The whole reason `decided_unix` is an `Option` and not a `0`: a zero
    /// would print as an epoch date and read as «decided in 1970», and any
    /// consumer comparing it against `maxAgeSeconds` would call it expired
    /// rather than absent. ADR-0141 D4 keeps «unknown» a state of its own.
    #[test]
    fn a_fresh_record_has_not_decided_anything() {
        let dir = tempfile::tempdir().unwrap();
        let store = ComputePlacementStore::open(dir.path()).unwrap();
        store.save(&rec("erp-db")).unwrap();
        assert_eq!(store.load("erp-db").unwrap().decided_unix, None);
    }

    /// A name with a dot would collide with the `.json` the path appends.
    #[test]
    fn a_dot_in_a_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = ComputePlacementStore::open(dir.path()).unwrap();
        let mut bad = rec("erp.db");
        bad.name = "erp.db".into();
        assert!(store.save(&bad).is_err());
    }

    /// One unreadable record must not make the listing answer «none».
    #[test]
    fn an_unparsable_file_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let store = ComputePlacementStore::open(dir.path()).unwrap();
        store.save(&rec("good")).unwrap();
        fs::write(dir.path().join("placements/bad.json"), b"{not json").unwrap();
        assert_eq!(store.list().len(), 1);
    }
}
