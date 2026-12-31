//! Replacing the installed files, with a way back.
//!
//! The swap is a rename in the directory of the file it replaces. Writing over a
//! running program fails on Linux (`ETXTBSY`) and leaves macOS with a cached
//! signature that kills the next run; a rename does neither, and a process that
//! is running keeps the file it started from.

use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// Where the replaced files are kept, beside the installed ones.
pub const PREVIOUS_DIR: &str = ".delonix-previous";

/// The directory a `delonix` is installed in.
#[derive(Debug, Clone)]
pub struct Installation {
    dir: PathBuf,
    /// Whether changing it needs `sudo`.
    elevate: bool,
}

/// A file to install: its name in the directory, and where the new one is.
pub type NewFile = (String, PathBuf);

impl Installation {
    /// The installation of the program `exe`, which has to be called `name`.
    pub fn of(exe: &Path, name: &str) -> Result<Self> {
        let refuse = |why: &str| Error::NotOurs(format!("{} {why}", exe.display()));
        if exe.file_name().and_then(|n| n.to_str()) != Some(name) {
            return Err(refuse(&format!(
                "is not an installed `{name}`, so it is not upgraded"
            )));
        }
        let dir = exe
            .parent()
            .ok_or_else(|| refuse("has no directory"))?
            .to_path_buf();
        if dir == Path::new("/usr/bin") || dir == Path::new("/bin") {
            return Err(refuse(
                "belongs to this system's package manager; upgrade it from there",
            ));
        }
        let elevate = !writable(&dir);
        if elevate && cfg!(windows) {
            return Err(Error::NotWritable(format!(
                "cannot write to {}",
                dir.display()
            )));
        }
        Ok(Self { dir, elevate })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether [`apply`](Self::apply) will ask for `sudo`.
    pub fn needs_root(&self) -> bool {
        self.elevate
    }

    /// Of `names`, the ones installed here.
    pub fn present(&self, names: &[&str]) -> Vec<String> {
        names
            .iter()
            .filter(|n| self.dir.join(n).is_file())
            .map(|n| n.to_string())
            .collect()
    }

    /// The files the last upgrade replaced.
    pub fn previous(&self) -> Vec<NewFile> {
        std::fs::read_dir(self.dir.join(PREVIOUS_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
            .collect()
    }

    /// Replace `files`, then ask `check` whether the result works. If it does not,
    /// or a step fails half way, the files that were here are put back.
    ///
    /// The replaced files stay in [`PREVIOUS_DIR`], so applying
    /// [`previous`](Self::previous) undoes it later.
    pub fn apply(
        &self,
        files: &[NewFile],
        check: impl FnOnce() -> std::result::Result<(), String>,
    ) -> Result<()> {
        // All staged before anything is replaced. `files` may be the previous ones,
        // so this also has to come before that directory is written again.
        for (name, from) in files {
            self.copy(from, &self.staged(name))?;
        }
        self.keep(files)?;
        let outcome = files
            .iter()
            .try_for_each(|(name, _)| self.rename(&self.staged(name), &self.dir.join(name)))
            .map_err(|e| e.to_string())
            .and_then(|()| check());
        let Err(cause) = outcome else {
            return Ok(());
        };
        let back = self.previous().into_iter().try_for_each(|(name, from)| {
            self.copy(&from, &self.staged(&name))?;
            self.rename(&self.staged(&name), &self.dir.join(&name))
        });
        let end = match back {
            Ok(()) => "The previous version was put back".to_string(),
            Err(e) => format!(
                "Putting the previous version back ALSO failed: {e}. Its files are in {}",
                self.dir.join(PREVIOUS_DIR).display()
            ),
        };
        Err(Error::Undone(format!("{cause}. {end}")))
    }

    fn staged(&self, name: &str) -> PathBuf {
        self.dir.join(format!(".{name}.new"))
    }

    /// Copy the files about to be replaced into [`PREVIOUS_DIR`].
    fn keep(&self, files: &[NewFile]) -> Result<()> {
        let to = self.dir.join(PREVIOUS_DIR);
        let part = self.dir.join(format!("{PREVIOUS_DIR}.new"));
        self.remove_dir(&part)?;
        self.create_dir(&part)?;
        for (name, _) in files {
            let old = self.dir.join(name);
            if old.exists() {
                self.copy(&old, &part.join(name))?;
            }
        }
        self.remove_dir(&to)?;
        self.rename(&part, &to)
    }
}

/// Asked by writing: a mode says nothing about a read-only mount or an ACL.
fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".delonix-probe-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Commands and not `std::fs`, so that the same steps run with `sudo` or without.
#[cfg(unix)]
impl Installation {
    fn tool(&self, program: &str, args: &[&std::ffi::OsStr]) -> Result<()> {
        use std::io::IsTerminal;
        use std::process::Command;
        let mut c = if self.elevate {
            let mut c = Command::new("sudo");
            if !std::io::stdin().is_terminal() {
                c.arg("-n"); // nobody to type a password
            }
            c.arg(program);
            c
        } else {
            Command::new(program)
        };
        // stderr is left alone: it is where `sudo` asks for the password.
        let status = c.args(args).status().map_err(|e| {
            Error::NotWritable(format!("cannot change {}: {e}", self.dir.display()))
        })?;
        if status.success() {
            return Ok(());
        }
        let what = format!("`{program}` failed in {} ({status})", self.dir.display());
        Err(if self.elevate {
            Error::NotWritable(format!("{what}; it needs root"))
        } else {
            Error::Io(std::io::Error::other(what))
        })
    }

    fn copy(&self, from: &Path, to: &Path) -> Result<()> {
        // A new file, never the old one's content replaced.
        self.tool("rm", &["-f".as_ref(), to.as_ref()])?;
        self.tool("cp", &[from.as_ref(), to.as_ref()])?;
        self.tool("chmod", &["0755".as_ref(), to.as_ref()])
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        self.tool("mv", &["-f".as_ref(), from.as_ref(), to.as_ref()])
    }

    fn create_dir(&self, dir: &Path) -> Result<()> {
        self.tool("mkdir", &[dir.as_ref()])
    }

    fn remove_dir(&self, dir: &Path) -> Result<()> {
        self.tool("rm", &["-rf".as_ref(), dir.as_ref()])
    }
}

#[cfg(windows)]
impl Installation {
    fn copy(&self, from: &Path, to: &Path) -> Result<()> {
        std::fs::copy(from, to)?;
        Ok(())
    }

    /// Windows refuses to replace a program that is running and allows renaming
    /// it, so the old one steps aside first. `install.ps1` uses the same name and
    /// both clean up what an earlier run could not delete.
    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let mut aside = None;
        if to.is_file() {
            let name = to
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let prefix = format!("{name}.old-");
            for e in std::fs::read_dir(&self.dir)?.flatten() {
                if e.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let old = self.dir.join(format!("{prefix}{nanos}"));
            std::fs::rename(to, &old)?;
            aside = Some(old);
        }
        if let Err(e) = std::fs::rename(from, to) {
            if let Some(old) = aside {
                let _ = std::fs::rename(old, to);
            }
            return Err(e.into());
        }
        Ok(())
    }

    fn create_dir(&self, dir: &Path) -> Result<()> {
        Ok(std::fs::create_dir(dir)?)
    }

    fn remove_dir(&self, dir: &Path) -> Result<()> {
        match std::fs::remove_dir_all(dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        inst: Installation,
        new: PathBuf,
    }

    /// `delonix` and `delonix-mcp` installed at "old", with "new" ones to install.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let new = tmp.path().join("new");
        for (d, text) in [(&bin, "old"), (&new, "new")] {
            std::fs::create_dir(d).unwrap();
            for n in ["delonix", "delonix-mcp"] {
                std::fs::write(d.join(n), text).unwrap();
            }
        }
        let inst = Installation::of(&bin.join("delonix"), "delonix").unwrap();
        Fixture {
            _tmp: tmp,
            inst,
            new,
        }
    }

    impl Fixture {
        fn files(&self) -> Vec<NewFile> {
            ["delonix", "delonix-mcp"]
                .map(|n| (n.to_string(), self.new.join(n)))
                .to_vec()
        }
        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.inst.dir().join(name)).unwrap()
        }
        fn names(&self) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(self.inst.dir())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|n| !n.contains(".old-"))
                .collect();
            v.sort();
            v
        }
    }

    #[test]
    fn an_upgrade_replaces_every_file_and_can_be_undone_and_redone() {
        let f = fixture();
        assert!(!f.inst.needs_root());
        f.inst.apply(&f.files(), || Ok(())).unwrap();
        assert_eq!(
            (f.read("delonix"), f.read("delonix-mcp")),
            ("new".into(), "new".into())
        );
        assert_eq!(f.names(), [PREVIOUS_DIR, "delonix", "delonix-mcp"]);

        f.inst.apply(&f.inst.previous(), || Ok(())).unwrap();
        assert_eq!(
            (f.read("delonix"), f.read("delonix-mcp")),
            ("old".into(), "old".into())
        );
        f.inst.apply(&f.inst.previous(), || Ok(())).unwrap();
        assert_eq!(f.read("delonix"), "new");
    }

    #[test]
    fn a_version_that_does_not_work_is_taken_back() {
        let f = fixture();
        let e = f
            .inst
            .apply(&f.files(), || {
                assert_eq!(f.read("delonix"), "new", "checked in place, not before");
                Err("it does not start".into())
            })
            .unwrap_err();
        assert!(matches!(e, Error::Undone(_)), "{e}");
        assert!(e.to_string().contains("it does not start"), "{e}");
        assert!(e.to_string().contains("was put back"), "{e}");
        assert_eq!(
            (f.read("delonix"), f.read("delonix-mcp")),
            ("old".into(), "old".into())
        );
    }

    #[test]
    fn a_missing_new_file_is_found_before_anything_is_replaced() {
        let f = fixture();
        std::fs::remove_file(f.new.join("delonix-mcp")).unwrap();
        f.inst
            .apply(&f.files(), || panic!("nothing to check"))
            .unwrap_err();
        assert_eq!(
            (f.read("delonix"), f.read("delonix-mcp")),
            ("old".into(), "old".into())
        );
    }

    /// What `cp` over a running program cannot do.
    #[cfg(unix)]
    #[test]
    fn a_running_program_is_replaced_and_keeps_running() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("delonix");
        // `cp` and not `fs::copy`: a child that another test forks would inherit
        // our descriptor open for writing, and Linux would refuse to run the file.
        // A shell and not `sleep`, which Ubuntu 26.04 has inside one `coreutils`
        // program that refuses to run under another name.
        let cp = std::process::Command::new("cp")
            .arg("/bin/sh")
            .arg(&exe)
            .status();
        assert!(cp.unwrap().success());
        let mut child = std::process::Command::new(&exe)
            .args(["-c", "read line"])
            .stdin(std::process::Stdio::piped()) // open, so it waits
            .spawn()
            .unwrap();
        let new = tmp.path().join("other");
        std::fs::write(&new, "new").unwrap();
        let inst = Installation::of(&exe, "delonix").unwrap();
        inst.apply(&[("delonix".into(), new)], || Ok(())).unwrap();
        let alive = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(alive);
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
    }

    #[test]
    fn what_we_did_not_install_is_left_alone() {
        let why = |p: &str| {
            Installation::of(Path::new(p), "delonix")
                .unwrap_err()
                .to_string()
        };
        assert!(why("/opt/x/delonix-0.2.1.bak").contains("not an installed"));
        #[cfg(unix)]
        assert!(why("/usr/bin/delonix").contains("package manager"));
    }
}
