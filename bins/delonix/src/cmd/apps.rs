//! `delonix app new | ls | get | rm` — the application, registered (ADR-0127 D4).
//!
//! `app new` writes the project a template generates and records it on this
//! node under its name, so it can be named afterwards — `app deploy --name`
//! from anywhere, `app ls`, and the node API's `AppService` later (D7) — rather
//! than addressed by whatever directory someone happens to stand in.
//! `init -t` keeps working and hands over to it.
//!
//! The record (`delonix_model::app_record`) is per node and carries no tenant;
//! `app rm` forgets it and never touches the directory.

use std::path::{Path, PathBuf};

use delonix_model::app_record::{self, AppRecord};
use delonix_model::{Error, Result};

use super::util::state_root;

/// The record of `name`, if this node has one.
pub(crate) fn load(root: &Path, name: &str) -> Result<Option<AppRecord>> {
    let path = app_record::record_path(root, name);
    app_record::decode_read(std::fs::read(&path), &path)
}

fn save(root: &Path, rec: &AppRecord) -> Result<()> {
    let dir = app_record::records_dir(root);
    std::fs::create_dir_all(&dir).map_err(|e| Error::Invalid(format!("{}: {e}", dir.display())))?;
    delonix_state::write_atomic(
        &app_record::record_path(root, &rec.name),
        &app_record::encode(rec)?,
    )
    .map_err(|e| Error::Invalid(e.to_string()))
}

fn absolute(dir: &Path) -> PathBuf {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    // `.` and `a/../b` collapsed, so the record and a comparison against it
    // name the directory one way.
    std::fs::canonicalize(&abs).unwrap_or(abs)
}

/// What a name already registered elsewhere means for a new registration in
/// `dir`: the same directory is a regeneration, a directory that is gone left
/// a stale record behind, and one that still exists is somebody else's.
#[derive(Debug, PartialEq, Eq)]
enum Existing {
    None,
    Same,
    Stale(PathBuf),
    Taken(PathBuf),
}

fn existing(prev: Option<&AppRecord>, dir: &Path) -> Existing {
    match prev {
        None => Existing::None,
        Some(r) if r.dir == dir => Existing::Same,
        Some(r) if !r.dir.exists() => Existing::Stale(r.dir.clone()),
        Some(r) => Existing::Taken(r.dir.clone()),
    }
}

/// `app new -t <template> --name <name> [-d DIR]` — and what `init -t` hands
/// over to, with `dir` the directory it was run in.
#[allow(clippy::too_many_arguments)]
pub(crate) fn new(
    template: String,
    name: String,
    dir: Option<PathBuf>,
    force: bool,
    template_version: Option<String>,
    up: bool,
    edge: super::scaffold::EdgeArgs,
) -> Result<()> {
    if template == "list" {
        return Err(Error::Invalid(
            super::po::t(
                "`list` is not a template — `delonix init --template list` prints the templates",
            )
            .into(),
        ));
    }
    super::scaffold::check_project_name(&name)?;
    let dir = dir.unwrap_or_else(|| PathBuf::from(&name));
    let abs = absolute(&dir);
    let root = state_root();
    let prev = load(&root, &name)?;
    let created_unix = match existing(prev.as_ref(), &abs) {
        Existing::Taken(other) => {
            return Err(Error::Invalid(super::po::tf(
                "application '{name}' is already registered at {dir} — `delonix app rm --name {name}` forgets it (the directory stays), or choose another --name",
                &[("name", &name), ("dir", &other.display().to_string())],
            )))
        }
        Existing::Stale(gone) => {
            super::output::info(&super::po::tf(
                "application '{name}' was registered at {dir}, which no longer exists — registering it here instead",
                &[("name", &name), ("dir", &gone.display().to_string())],
            ));
            now()
        }
        Existing::Same => prev.as_ref().map_or_else(now, |r| r.created_unix),
        Existing::None => now(),
    };
    // Only once the name is ours: a refusal leaves no empty directory behind.
    std::fs::create_dir_all(&dir).map_err(|e| Error::Invalid(format!("{}: {e}", dir.display())))?;
    let abs = absolute(&dir);
    super::stack::init_for(
        super::scaffold::Target::Stack,
        dir,
        Some(name.clone()),
        None,
        force,
        Some(template.clone()),
        template_version,
        up,
        edge,
    )?;
    save(
        &root,
        &AppRecord {
            name: name.clone(),
            dir: abs.clone(),
            template: Some(super::scaffold::canonical_template(&template).to_string()),
            created_unix,
        },
    )?;
    println!(
        "{}",
        super::po::tf(
            "application '{name}' registered on this node → {dir}",
            &[("name", &name), ("dir", &abs.display().to_string())],
        )
    );
    Ok(())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Every record on this node, by name.
fn all(root: &Path) -> Result<Vec<AppRecord>> {
    let dir = app_record::records_dir(root);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::Invalid(format!("{}: {e}", dir.display()))),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|x| x == "json") {
            if let Some(r) = app_record::decode_read(std::fs::read(&path), &path)? {
                out.push(r);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The directory as `ls`/`get` show it: a record whose directory is gone says so.
fn dir_cell(r: &AppRecord) -> String {
    if r.dir.exists() {
        r.dir.display().to_string()
    } else {
        super::po::tf("{dir} (gone)", &[("dir", &r.dir.display().to_string())])
    }
}

/// `app ls`.
pub(crate) fn ls() -> Result<()> {
    let apps = all(&state_root())?;
    if apps.is_empty() {
        println!(
            "{}",
            super::po::t(
                "no application is registered on this node — `delonix app new -t <template> --name <name>` creates one"
            )
        );
        return Ok(());
    }
    let mut t = super::output::Table::new(&["NAME", "TEMPLATE", "DIRECTORY", "CREATED"]);
    for r in &apps {
        t.row(vec![
            r.name.clone(),
            r.template.clone().unwrap_or_else(|| "-".into()),
            dir_cell(r),
            super::output::fmt_age(r.created_unix),
        ]);
    }
    t.print();
    Ok(())
}

fn not_found(name: &str) -> Error {
    Error::NotFound(super::po::tf(
        "application '{name}' (`delonix app ls` lists them)",
        &[("name", name)],
    ))
}

/// `app get --name <name>`.
pub(crate) fn get(name: &str) -> Result<()> {
    let r = load(&state_root(), name)?.ok_or_else(|| not_found(name))?;
    let mut d = super::output::Describe::new();
    d.field("Name", &r.name);
    d.field("Directory", dir_cell(&r));
    d.field_opt("Template", r.template.as_deref());
    let stack = r.dir.join("stack.yaml");
    d.field_opt("Stack", stack.exists().then(|| stack.display().to_string()));
    d.field("Created", super::output::fmt_age(r.created_unix));
    d.print();
    Ok(())
}

/// `app rm --name <name>`: forgets the record, never the directory.
pub(crate) fn rm(name: &str) -> Result<()> {
    let root = state_root();
    let r = load(&root, name)?.ok_or_else(|| not_found(name))?;
    let path = app_record::record_path(&root, name);
    std::fs::remove_file(&path).map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    println!(
        "{}",
        super::po::tf(
            "application '{name}' forgotten — {dir} is untouched",
            &[("name", name), ("dir", &r.dir.display().to_string())],
        )
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(dir: &Path) -> AppRecord {
        AppRecord {
            name: "loja".into(),
            dir: dir.to_path_buf(),
            template: Some("go".into()),
            created_unix: 1,
        }
    }

    /// A name already registered: the same directory is a regeneration, a
    /// directory that is gone was a stale record, and one that still exists is
    /// refused — `app deploy --name` has to mean one directory.
    #[test]
    fn a_name_registered_elsewhere_is_refused_only_while_that_directory_exists() {
        let here = tempfile::tempdir().unwrap();
        let there = tempfile::tempdir().unwrap();
        assert_eq!(existing(None, here.path()), Existing::None);
        assert_eq!(
            existing(Some(&rec(here.path())), here.path()),
            Existing::Same
        );
        assert_eq!(
            existing(Some(&rec(there.path())), here.path()),
            Existing::Taken(there.path().to_path_buf())
        );
        let gone = there.path().join("removed");
        assert_eq!(
            existing(Some(&rec(&gone)), here.path()),
            Existing::Stale(gone.clone())
        );
    }

    #[test]
    fn records_are_listed_by_name_and_a_damaged_one_is_named() {
        let root = tempfile::tempdir().unwrap();
        let mut b = rec(Path::new("/b"));
        b.name = "b".into();
        let mut a = rec(Path::new("/a"));
        a.name = "a".into();
        save(root.path(), &b).unwrap();
        save(root.path(), &a).unwrap();
        let names: Vec<String> = all(root.path())
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(load(root.path(), "a").unwrap(), Some(a));
        assert_eq!(load(root.path(), "nope").unwrap(), None);
        std::fs::write(app_record::record_path(root.path(), "c"), "{").unwrap();
        let err = all(root.path()).unwrap_err().to_string();
        assert!(err.contains("apps/c.json is damaged"), "{err}");
    }
}
