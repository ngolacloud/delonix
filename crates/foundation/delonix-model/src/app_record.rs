//! The application record (ADR-0127 D4): what `app new` registers on this node,
//! so an application can be named — by `app deploy --name`, by `app ls`, and by
//! the node API's `AppService` later (D7) — instead of being addressed by the
//! directory someone happens to stand in.
//!
//! One file per application under `<root>/apps/`. The record is per node and
//! carries no tenant (guard-rail 2, ADR-0010, ADR-0114 D1): which tenant owns
//! which node is decided above the engine.
//!
//! Every writer and reader goes through [`record_path`], [`encode`] and
//! [`decode_read`], the shape `node_meta` keeps for the node record: the
//! judgement lives here, and each caller is left with the syscall, so a second
//! copy of the JSON or of the damaged-record message cannot drift from this one.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// One registered application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppRecord {
    /// The application's name: the project name its template was rendered
    /// with, and the file name of this record.
    pub name: String,
    /// The directory the project lives in, absolute. `app rm` forgets the
    /// record and never touches it.
    pub dir: PathBuf,
    /// The template it was generated from, when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// When it was registered.
    pub created_unix: u64,
}

/// The folder of the records.
pub fn records_dir(root: &Path) -> PathBuf {
    root.join("apps")
}

/// The record of `name`.
pub fn record_path(root: &Path, name: &str) -> PathBuf {
    records_dir(root).join(format!("{name}.json"))
}

/// An application name: lowercase letters, digits and inner hyphens, at most 63
/// — the project-name rule of the templates, because the name becomes a
/// container name, an image tag, a namespace and this record's file name.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// The bytes of a record.
pub fn encode(record: &AppRecord) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(record)
        .map_err(|e| Error::Invalid(format!("application '{}': {e}", record.name)))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// A record from the result of reading `path`: `None` when there is none, and
/// a damaged file named with the way out.
pub fn decode_read(read: std::io::Result<Vec<u8>>, path: &Path) -> Result<Option<AppRecord>> {
    match read {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            Error::Invalid(format!(
                "application record {} is damaged ({e}) — restore it, or remove it by hand to forget the application",
                path.display()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Invalid(format!(
            "application record {}: {e}",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec() -> AppRecord {
        AppRecord {
            name: "loja".into(),
            dir: "/srv/loja".into(),
            template: Some("go".into()),
            created_unix: 1_765_000_000,
        }
    }

    #[test]
    fn a_record_round_trips_and_lives_under_apps() {
        let r = rec();
        let back = decode_read(Ok(encode(&r).unwrap()), Path::new("x")).unwrap();
        assert_eq!(back, Some(r));
        assert_eq!(
            record_path(Path::new("/var/lib/delonix"), "loja"),
            Path::new("/var/lib/delonix/apps/loja.json")
        );
    }

    #[test]
    fn a_missing_record_is_none_and_a_damaged_one_says_where() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(decode_read(Err(missing), Path::new("x")).unwrap(), None);
        let err = decode_read(Ok(b"{".to_vec()), Path::new("/r/apps/loja.json"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("/r/apps/loja.json is damaged"), "{err}");
        // A field this version does not know is damage, not something to drop
        // on the next write.
        let extra = br#"{"name":"a","dir":"/a","created_unix":1,"tenant":"t"}"#.to_vec();
        assert!(decode_read(Ok(extra), Path::new("x")).is_err());
    }

    #[test]
    fn names_follow_the_project_rule() {
        for ok in ["loja", "a", "loja-2", "x9"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "Loja",
            "-loja",
            "loja-",
            "lo_ja",
            "../x",
            &"a".repeat(64),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
