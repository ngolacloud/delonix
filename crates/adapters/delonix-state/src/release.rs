//! Release records under `<root>/releases` — ADR-0137 D4, guard 1.
//!
//! D4 lets a run propose a **release** instead of a commit back to the
//! configuration repository, and names the honest cost of that: the git tree no
//! longer fully determines what is applied, because the manifest names a
//! release and the node resolves it to a digest. The first of the three guards
//! the decision includes is this module: *"a release record is append-only and
//! named by digest. Nothing is mutated in place."*
//!
//! So the digest **is the file name**: `<root>/releases/<ns>.<release>/
//! <algorithm>-<hex>.json`. A release is not a row that moves; it is a set of
//! artefacts, each named by what it is. There is no `current` file and no
//! symlink to swap, because there is nothing a later run could point them at
//! without mutating the answer to "what was released".
//!
//! **A second run that produces the same digest changes nothing.** [`append`]
//! writes only when the file is absent and otherwise hands back the record that
//! is already there, so the caller can say so. That is what append-only has to
//! mean here: two runs of one commit, or two commits that build reproducibly to
//! the same bytes, are the same artefact, and the release of it happened the
//! first time. Overwriting would mutate in place; refusing would fail a rerun
//! that did nothing wrong.
//!
//! The **ordering** of a release's records lives in `created_unix` inside each
//! one, not in the directory. Nothing needs it to resolve a reference: D4's
//! second guard is that a release reference is pinned and *"there is no
//! `latest`"*, so no caller ever asks this store for "the most recent" — the
//! field is there for an operator reading the history.
//!
//! [`append`]: ReleaseStore::append

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// One released artefact: the digest, the commit it came from, and the
/// provenance that answers "released by what, from where".
///
/// ADR-0137 D4 guard 3 wants "what is live, and from which commit" answerable
/// **from the node alone**. Every field below exists so that reading one file
/// answers it without reaching the forge: the digest says what, `commit` and
/// `source_url`/`source_ref` say from where, and `pipeline`/`run_id`/`step` say
/// which run of which pipeline put it there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseRecord {
    pub namespace: String,
    /// The `release:` name a publish step carried — what a manifest refers to.
    pub release: String,
    /// The registry's **manifest** digest, `sha256:…`. The key of the record,
    /// and the one identifier anything that pulls this image can use.
    pub digest: String,
    /// The reference the step published to, tag included. Informative: the
    /// digest is what resolves, and a tag can move under it.
    pub image: String,
    /// The commit the run built.
    pub commit: String,
    /// The pipeline that released it, as `<namespace>/<name>`.
    pub pipeline: String,
    pub run_id: String,
    /// The step that published it.
    pub step: String,
    pub source_url: String,
    pub source_ref: String,
    pub created_unix: u64,
}

/// Release store under `<root>/releases`.
pub struct ReleaseStore {
    root: PathBuf,
}

impl ReleaseStore {
    /// Opens (creating) the store. `base` = `$DELONIX_ROOT`.
    ///
    /// 0755, like the pipeline store beside it and for the same reason: a
    /// release record carries no secret. Every credential involved in producing
    /// it was a NAME of a `kind: Secret` (ADR-0137 D5), and the record keeps
    /// only digests, a commit and names.
    pub fn open(base: impl Into<PathBuf>) -> Result<Self> {
        let root = base.into().join("releases");
        fs::create_dir_all(&root)?;
        let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o755));
        Ok(Self { root })
    }

    /// Opens an existing store without creating anything: `None` when this node
    /// has no `releases` directory, so nothing was ever released.
    pub fn open_existing(base: impl Into<PathBuf>) -> Result<Option<Self>> {
        let root = base.into().join("releases");
        Ok(root.is_dir().then_some(Self { root }))
    }

    fn dir(&self, namespace: &str, release: &str) -> PathBuf {
        self.root.join(format!("{namespace}.{release}"))
    }

    /// The file a digest is stored at.
    ///
    /// `sha256:ab…` becomes `sha256-ab….json`: the `:` is replaced because a
    /// colon in a file name is legal on Linux and a trap everywhere a path is
    /// copied into a URL, an archive or a Windows share. The algorithm is kept
    /// rather than dropped, so a record written when something other than
    /// sha256 is in use cannot collide with one written now.
    fn path(&self, namespace: &str, release: &str, digest: &str) -> PathBuf {
        self.dir(namespace, release)
            .join(format!("{}.json", digest.replace(':', "-")))
    }

    /// Appends a record, or reports the one already there.
    ///
    /// `Ok(None)` — the record was written. `Ok(Some(existing))` — this digest
    /// was already released under this name, and **nothing was changed**; the
    /// returned record says by which run and when, which is the sentence a rerun
    /// should print instead of claiming it released something.
    pub fn append(&self, r: &ReleaseRecord) -> Result<Option<ReleaseRecord>> {
        if !valid_segment(&r.release) || !valid_segment(&r.namespace) {
            return Err(Error::InvalidPipelineName(format!(
                "{}/{}",
                r.namespace, r.release
            )));
        }
        if !is_digest(&r.digest) {
            return Err(Error::InvalidPipelineName(format!(
                "{}/{}: digest {:?}",
                r.namespace, r.release, r.digest
            )));
        }
        let path = self.path(&r.namespace, &r.release, &r.digest);
        if let Ok(raw) = fs::read(&path) {
            // A record that does not parse is NOT treated as absent: that would
            // overwrite it, which is the one thing this store promises not to
            // do. It is reported as a corrupt record instead.
            return match serde_json::from_slice::<ReleaseRecord>(&raw) {
                Ok(existing) => Ok(Some(existing)),
                Err(e) => Err(Error::InvalidPipelineName(format!(
                    "{}: unreadable release record ({e}) — it is not overwritten",
                    path.display()
                ))),
            };
        }
        fs::create_dir_all(self.dir(&r.namespace, &r.release))?;
        crate::write_atomic_mode(&path, &serde_json::to_vec(r)?, Some(0o644))?;
        Ok(None)
    }

    /// One record, by digest.
    pub fn load(&self, namespace: &str, release: &str, digest: &str) -> Result<ReleaseRecord> {
        let path = self.path(namespace, release, digest);
        let raw = fs::read(&path)
            .map_err(|_| Error::NoSuchPipeline(format!("{namespace}/{release}@{digest}")))?;
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Every record of one release, newest first.
    ///
    /// A file that does not parse is SKIPPED rather than failing the listing:
    /// one unreadable record must not make the history answer "none", which is
    /// the false negative the image store's `(unreadable)` bug had (#1237).
    pub fn list(&self, namespace: &str, release: &str) -> Vec<ReleaseRecord> {
        let Ok(entries) = fs::read_dir(self.dir(namespace, release)) else {
            return Vec::new();
        };
        let mut out: Vec<ReleaseRecord> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| fs::read(e.path()).ok())
            .filter_map(|raw| serde_json::from_slice(&raw).ok())
            .collect();
        out.sort_by(|a, b| {
            b.created_unix
                .cmp(&a.created_unix)
                .then_with(|| a.digest.cmp(&b.digest))
        });
        out
    }

    /// The record for a digest, whatever release it was published under, or
    /// `None` when this node released nothing with that digest.
    ///
    /// ADR-0143 D7 needs exactly this and nothing more: at apply, a manifest
    /// carries a **pinned digest** and the question is "was this built here, and
    /// by what". The digest is the file name, so the answer costs one `stat`
    /// per release rather than a parse of every record — a directory holding a
    /// thousand records of other digests is not read at all.
    ///
    /// A digest published under TWO release names is attested either way; the
    /// first in [`releases`]'s sorted order is returned, so the answer does not
    /// depend on directory order. A record that does not parse is skipped, like
    /// everywhere else here: an unreadable file must not make the node answer
    /// "never released" about something it did release.
    ///
    /// [`releases`]: ReleaseStore::releases
    pub fn find_by_digest(&self, digest: &str) -> Option<ReleaseRecord> {
        if !is_digest(digest) {
            return None;
        }
        self.releases().into_iter().find_map(|(ns, release)| {
            let raw = fs::read(self.path(&ns, &release, digest)).ok()?;
            serde_json::from_slice(&raw).ok()
        })
    }

    /// The releases this node holds, as `(namespace, release)`.
    pub fn releases(&self) -> Vec<(String, String)> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut out: Vec<(String, String)> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.split_once('.')
                    .map(|(ns, rel)| (ns.to_string(), rel.to_string()))
            })
            .collect();
        out.sort();
        out
    }
}

/// `<algorithm>:<hex>`, with a hex half of at least 32 characters. The shape a
/// registry returns, checked so that a file is never named after something that
/// is not a digest at all.
///
/// Public because the attestation of ADR-0143 D7 asks the same question of an
/// image reference a manifest wrote, and two implementations of "is this a
/// digest" would be two chances to disagree about `sha256:` with nothing after
/// it.
pub fn is_digest(s: &str) -> bool {
    match s.split_once(':') {
        Some((alg, hex)) => {
            !alg.is_empty()
                && alg
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                && hex.len() >= 32
                && hex.chars().all(|c| c.is_ascii_hexdigit())
        }
        None => false,
    }
}

/// The same segment rule the pipeline store uses, for the same reason: the name
/// becomes a path component.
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

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().to_path_buf();
        (t, p)
    }

    const DIGEST: &str = "sha256:ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12";

    fn record(run: &str) -> ReleaseRecord {
        ReleaseRecord {
            namespace: "production".into(),
            release: "web".into(),
            digest: DIGEST.into(),
            image: "registry.internal/apps/web:abc1234".into(),
            commit: "abc1234".into(),
            pipeline: "production/web".into(),
            run_id: run.into(),
            step: "publish".into(),
            source_url: "ssh://git@example.com/apps/web.git".into(),
            source_ref: "refs/heads/main".into(),
            created_unix: 1_765_900_000,
        }
    }

    /// Guard 1: the record is named by digest and a second run that produces
    /// the same digest **changes nothing** — it is told what is already there.
    #[test]
    fn a_release_record_is_named_by_digest_and_never_mutated() {
        let (_t, root) = tmp();
        let store = ReleaseStore::open(&root).unwrap();

        assert_eq!(store.append(&record("run-1")).unwrap(), None, "written");

        let path = root
            .join("releases")
            .join("production.web")
            .join(format!("{}.json", DIGEST.replace(':', "-")));
        assert!(path.is_file(), "named by the digest: {}", path.display());

        // The same artefact, a later run. The release happened the first time.
        let again = store
            .append(&record("run-2"))
            .unwrap()
            .expect("already there");
        assert_eq!(again.run_id, "run-1", "the first run keeps the release");
        assert_eq!(
            store.load("production", "web", DIGEST).unwrap().run_id,
            "run-1",
            "nothing was mutated in place"
        );
        assert_eq!(store.list("production", "web").len(), 1);
    }

    /// A file that cannot be parsed is reported, never overwritten: silently
    /// replacing it is exactly the mutation this store promises not to do.
    #[test]
    fn an_unreadable_record_is_not_overwritten() {
        let (_t, root) = tmp();
        let store = ReleaseStore::open(&root).unwrap();
        store.append(&record("run-1")).unwrap();
        let path = root
            .join("releases")
            .join("production.web")
            .join(format!("{}.json", DIGEST.replace(':', "-")));
        fs::write(&path, b"not json").unwrap();

        let e = store.append(&record("run-2")).unwrap_err().to_string();
        assert!(e.contains("not overwritten"), "{e}");
        assert_eq!(fs::read(&path).unwrap(), b"not json", "left as it was");
    }

    /// The digest is the file name, so something that is not a digest must not
    /// reach it.
    #[test]
    fn only_a_digest_names_a_record() {
        let (_t, root) = tmp();
        let store = ReleaseStore::open(&root).unwrap();
        for bad in ["latest", "sha256:", "sha256:zz", "ab12cd34", ""] {
            let mut r = record("run-1");
            r.digest = bad.into();
            assert!(store.append(&r).is_err(), "refuses {bad:?}");
        }
        // And the name is a path component, so it follows the segment rule.
        let mut r = record("run-1");
        r.release = "../escape".into();
        assert!(
            store.append(&r).is_err(),
            "refuses a release name with '..'"
        );
    }

    /// The history is ordered by `created_unix`, newest first, and two
    /// namespaces may each hold a `web`.
    #[test]
    fn the_history_is_ordered_and_namespaced() {
        let (_t, root) = tmp();
        let store = ReleaseStore::open(&root).unwrap();
        let mut a = record("run-1");
        a.created_unix = 100;
        let mut b = record("run-2");
        b.digest = DIGEST.replace("ab12", "cd34");
        b.created_unix = 200;
        let mut other = record("run-3");
        other.namespace = "staging".into();
        store.append(&a).unwrap();
        store.append(&b).unwrap();
        store.append(&other).unwrap();

        let hist = store.list("production", "web");
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].created_unix, 200, "newest first");
        assert_eq!(store.list("staging", "web").len(), 1);
        assert_eq!(
            store.releases(),
            vec![
                ("production".to_string(), "web".to_string()),
                ("staging".to_string(), "web".to_string())
            ]
        );
    }

    /// ADR-0143 D7: a digest is looked up WITHOUT knowing its release, because
    /// a manifest carries the digest and nothing else. The lookup crosses
    /// namespaces, answers `None` for a digest this node never released, and
    /// refuses to treat something that is not a digest as one.
    #[test]
    fn a_digest_is_found_without_being_told_its_release() {
        let (_t, root) = tmp();
        let store = ReleaseStore::open(&root).unwrap();
        let mut staging = record("run-9");
        staging.namespace = "staging".into();
        staging.release = "api".into();
        staging.digest = DIGEST.replace("ab12", "cd34");
        staging.commit = "f00dbabe".into();
        store.append(&record("run-1")).unwrap();
        store.append(&staging).unwrap();

        let found = store.find_by_digest(DIGEST).expect("the production record");
        assert_eq!(found.release, "web");
        assert_eq!(found.commit, "abc1234");
        let found = store
            .find_by_digest(&staging.digest)
            .expect("the staging record, in another namespace");
        assert_eq!(found.namespace, "staging");
        assert_eq!(found.release, "api");
        assert_eq!(found.commit, "f00dbabe");

        assert!(
            store
                .find_by_digest(&DIGEST.replace("ab12", "9999"))
                .is_none(),
            "a digest this node never released is not attested"
        );
        assert!(
            store.find_by_digest("web:latest").is_none(),
            "a tag is not a digest and is never looked up as one"
        );
        assert!(
            store.find_by_digest("sha256:").is_none(),
            "an empty hex half is not a digest"
        );
    }

    /// An unreadable record must not make the node answer "never released"
    /// about a digest it did release — the same false negative the image
    /// store's `(unreadable)` bug had (#1237).
    #[test]
    fn an_unreadable_record_does_not_answer_never_released() {
        let (_t, root) = tmp();
        let store = ReleaseStore::open(&root).unwrap();
        let mut good = record("run-1");
        good.namespace = "staging".into();
        store.append(&good).unwrap();
        store.append(&record("run-2")).unwrap();
        // `production` sorts before `staging`, so the corrupt one is read first.
        fs::write(store.path("production", "web", DIGEST), b"{ not json").unwrap();

        let found = store
            .find_by_digest(DIGEST)
            .expect("the readable record, past the corrupt one");
        assert_eq!(found.namespace, "staging");
    }
}
